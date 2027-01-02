"""Compiled-C end-to-end tests for DP 1.4a DSC link training, teardown, rollback, Core EVO3/EVO4 pushbuffer emission, and DRM 31-bit clock validation."""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

if __package__:
    from .cc_helper import (
        KMS_FAIL_NOOP_STUB,
        KMS_DP_SLEEP_RESTORE_STUBS,
        KMS_HDMI_COMMIT_NOOP_STUBS,
        KMS_HW_DETACH_HEAD_CORE_STUB,
        KMS_HW_QUIESCE_HEADS_FOR_ENABLE_STUB,
        cc_cmd,
        extract_block,
    )
    from .hdmi_helper import hdmi_abi, hdmi_lib, host_rustc
else:
    from cc_helper import (
        KMS_FAIL_NOOP_STUB,
        KMS_DP_SLEEP_RESTORE_STUBS,
        KMS_HDMI_COMMIT_NOOP_STUBS,
        KMS_HW_DETACH_HEAD_CORE_STUB,
        KMS_HW_QUIESCE_HEADS_FOR_ENABLE_STUB,
        cc_cmd,
        extract_block,
    )
    from hdmi_helper import hdmi_abi, hdmi_lib, host_rustc

ROOT = Path(__file__).resolve().parents[2]
MODESET_SOURCE = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
DRM_SOURCE = ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MODESET_FFI_SOURCE = ROOT / "src/nvidia/kernel/modeset_ffi.rs"
DP_DSC_SOURCE = ROOT / "src/nvidia/src/gpu/dp_dsc.rs"
LE_SOURCE = ROOT / "src/nvidia/src/le.rs"

MOCK_HEADER = r"""
#include <assert.h>
#include <errno.h>
#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;

#define ARRAY_SIZE(x) (sizeof(x) / sizeof((x)[0]))
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_KMS_H_DISP_COMMON 0x00000073U
#define NV_KMS_H_NVDISPLAY   0x0000c770U
static unsigned int dpcd_caps_logs;
static void pr_info(const char *fmt, ...) {
    if (strstr(fmt, "DPCD caps:"))
        dpcd_caps_logs++;
}
static void pr_warn(const char *fmt, ...) { (void)fmt; }
#define pr_warn_ratelimited pr_info
#define msleep(ms) (sleep_calls++, last_sleep_ms = (ms))
#define usleep_range(lo, hi) ((void)(lo), (void)(hi))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define atomic_read(p) (*(p))
#define ktime_get_boottime_ns() 0ULL
#define NV_RS_KMS_ABI_FLAG_GMC (1U << 0)
struct mutex { bool held; };
static void mutex_lock(struct mutex *m) { assert(!m->held); m->held = true; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
#define lockdep_assert_held(m) assert((m)->held)
#define __ffs(x) ((u32)__builtin_ctz(x))
static struct mutex nv_rs_kms_lock;
static struct mutex nv_rs_dp_sink_lock;
static bool dp_notify_lt;
static bool dp_manual_at_init;

#include "dp_sink_caps.h"

extern int nv_rs_modeset_calc_dp_sst_watermark(const u8 *dp_caps_raw, u32 dp_caps_len,
                                               u32 link_bw, u32 lanes, u64 pclk_hz,
                                               u32 hactive, u32 htotal, u32 bpc,
                                               u32 *out_tu_size, u32 *out_watermark,
                                               u32 *out_hblank_sym, u32 *out_vblank_sym);

static inline u64 div_u64(u64 dividend, u32 divisor) {
    return dividend / divisor;
}

struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz;
    u32 hdisplay;
    u32 hsync_start;
    u32 hsync_end;
    u32 htotal;
    u32 vdisplay;
    u32 vsync_start;
    u32 vsync_end;
    u32 vtotal;
    u32 flags;
};

struct nv_rs_modeset_dma_buf {
    void *cpu_va;
};

struct nv_rs_kms_device {
    u32 h_client;
    bool removing;
    bool dp_manual_enabled;
    bool dp_uhbr_capable;
    u32 edp_dpy_mask;
    struct {
        u32 core_channel_class;
        u32 rm_abi_flags;
    } caps;
    struct nv_rs_kms_dp_sink dp_sink[32];
    struct nv_rs_kms_dp_caps_log dp_caps_log[32];
    u32 dp_sink_gen[32];
    struct mutex conn_probe_lock, commit_lock, dp_aux_lock[32];
    struct nv_rs_modeset_dma_buf core_pb;
    u32 core_put;
    u32 dsc_teardown_sink_mask;
    u32 hdmi_pending_disable_mask;
    u32 dsc_teardown_fec_mask;
    u32 dsc_teardown_fec_ready_mask;
    u32 dsc_teardown_sleep_mask;
    u32 dsc_disconnected_mask;
    u32 dp_link_down_mask;
    int dp_unplug_seq[32];
    u64 dsc_teardown_gen;
    struct {
        bool hw_active;
    } heads[NV_RS_KMS_MAX_HEADS];
};

static bool kms_dp_edid_identity_matches_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
                                                const struct nv_rs_kms_dp_sink *prev,
                                                struct nv_rs_kms_dp_sink *slot) {
    (void)dev; (void)dpy_id; (void)prev; (void)slot;
    return true;
}

struct rm_event {
    u32 h_object;
    u32 cmd;
    u32 size;
    u32 arg0;
    u32 arg1;
    u32 arg2;
    u32 arg3;
    u8  payload[84];
};

static struct rm_event log_ev[128];
static u32 log_n;
static u32 sleep_calls, last_sleep_ms;

/* Configurable mock hardware / GSP-RM behavior. */
static bool mock_caps_620_ok = true;
static bool mock_caps_580_ok = true;
static u32  mock_max_link_rate = 4; /* HBR3 */
static u32  mock_dp_vers = 0x3;     /* DP 1.2 + DP 1.4 */
static u32  mock_uhbr_mask = 0;
static bool mock_fec_supported = true;
static bool mock_dsc_supported = true;
static u32  mock_aux_defer_once = 0;
static u32  mock_aux_defer_addr = 0x00060U;
static u32  mock_aux_retry_st = 0;
static u32  mock_aux_retry_ms = 5;
static u32  mock_aux_hard_err = 0;
static u32  mock_aux_short_read_max = 0;
static u32  mock_aux_short_write_max = 0;
static bool mock_aux_ret_zero_sz = false;
static bool mock_aux_clamp_oversize = false;
static u8   mock_aux_write_buf[16];
static bool mock_aux_sink_enable_lost_reply = false;
static bool mock_aux_sink_disable_fail = false;
static bool mock_aux_fec_ready_clear_fail = false;
static bool mock_aux_0e_fail = false;
static u32  mock_aux_0e_fail_n = 0;
static bool mock_aux_ext_caps_fail = false;
static u32  mock_aux_base_caps_fail_n = 0;
static bool mock_flush_enter_fail = false;
static bool mock_flush_exit_fail = false;
static u32  mock_dp_ctrl_err = 0;
static u32  mock_dp_ctrl_st = 0;
static u32  mock_dp_ctrl_override_data = 0; /* 0 = echo requested data */
static u32  mock_dp_ctrl_retry_ms = 0;
static u32  mock_dp_ctrl_fail_n = 0;
static u32  mock_downspread = 1; /* GET_CAPS byte 0x1d; 0 disables downspread */
static u32  mock_phy_repeater = 0; /* GET_CAPS byte 0x1a */
static u8   mock_dpcd_coding = 0x01; /* 0x2206 / 0x0006; bit 1 = 128b/132b */
static u8   mock_dpcd_uhbr_rates = 0x00;
static u8   mock_lttpr_byte = 0x00;
static u32  mock_manual_dp_st = 0;
static u32  mock_dfp_phy = 0;
static bool mock_dp_manual_enabled = false;
static bool mock_config_stream_fail = false;
static bool mock_fec_cfg_fail = false;
static bool mock_fec_disable_fail = false;
static bool mock_uhbr_fail = false;
/* Exact valid AW3225QF DPCD 0x60..0x6f bytes verified by Rust DpSinkDscCaps::parse_dpcd. */
static u8   mock_dpcd_60[16] = {
    0x01, 0x21, 0x02, 0x03, 0x2b, 0x04, 0x01, 0x00,
    0x00, 0x03, 0x0e, 0x06, 0x08, 0x00, 0x00, 0x00,
};
static u8   mock_dpcd_0e = 0x00;            /* TRAINING_AUX_RD_INTERVAL: bit 7 = EXTENDED_RX_CAP */
static u8   mock_dpcd_01[2] = { 0x1e, 0x84 }; /* Base HBR3 (0x1e), 4 lanes + EF */
static u8   mock_dpcd_2201[2] = { 0x1e, 0x84 }; /* Extended HBR3 (0x1e), 4 lanes + EF */
static u8   mock_dpcd_90 = 0x01;
static u8   mock_sink_dsc_enable = 0x00;
static u8   mock_sink_fec_ready = 0x00;
static bool mock_gpu_fec_enabled = false;

static void reset_mock(void) {
    memset(log_ev, 0, sizeof(log_ev));
    log_n = 0;
    sleep_calls = 0;
    last_sleep_ms = 0;
    mock_caps_620_ok = true;
    mock_caps_580_ok = true;
    mock_max_link_rate = 4;
    mock_dp_vers = 0x3;
    mock_uhbr_mask = 0;
    mock_fec_supported = true;
    mock_dsc_supported = true;
    mock_aux_defer_once = 0;
    mock_aux_defer_addr = 0x00060U;
    mock_aux_retry_st = 0;
    mock_aux_retry_ms = 5;
    mock_aux_hard_err = 0;
    mock_aux_short_read_max = 0;
    mock_aux_short_write_max = 0;
    mock_aux_ret_zero_sz = false;
    mock_aux_clamp_oversize = false;
    memset(mock_aux_write_buf, 0, sizeof(mock_aux_write_buf));
    mock_aux_sink_enable_lost_reply = false;
    mock_aux_sink_disable_fail = false;
    mock_aux_fec_ready_clear_fail = false;
    mock_aux_0e_fail = false;
    mock_aux_0e_fail_n = 0;
    mock_aux_ext_caps_fail = false;
    mock_aux_base_caps_fail_n = 0;
    mock_flush_enter_fail = false;
    mock_flush_exit_fail = false;
    mock_dp_ctrl_err = 0;
    mock_dp_ctrl_st = 0;
    mock_dp_ctrl_override_data = 0;
    mock_dp_ctrl_retry_ms = 0;
    mock_dp_ctrl_fail_n = 0;
    mock_downspread = 1;
    mock_phy_repeater = 0;
    mock_dpcd_coding = 0x01;
    mock_dpcd_uhbr_rates = 0x00;
    mock_lttpr_byte = 0x00;
    mock_manual_dp_st = 0;
    mock_dfp_phy = 0;
    mock_dp_manual_enabled = false;
    mock_config_stream_fail = false;
    mock_fec_cfg_fail = false;
    mock_fec_disable_fail = false;
    mock_uhbr_fail = false;
    mock_dpcd_0e = 0x00;
    mock_dpcd_01[0] = 0x1e;
    mock_dpcd_01[1] = 0x84;
    mock_dpcd_2201[0] = 0x1e;
    mock_dpcd_2201[1] = 0x84;
    mock_dpcd_90 = 0x01;
    mock_sink_dsc_enable = 0x00;
    mock_sink_fec_ready = 0x00;
    mock_gpu_fec_enabled = false;
}

static void reset_dev_masks(struct nv_rs_kms_device *dev) {
    dev->dp_manual_enabled = false;
    dev->dp_uhbr_capable = false;
    dev->caps.rm_abi_flags = 0;
    dev->dsc_teardown_sink_mask = 0;
    dev->dsc_teardown_fec_mask = 0;
    dev->dsc_teardown_fec_ready_mask = 0;
    memset(dev->dp_sink, 0, sizeof(dev->dp_sink));
    dp_notify_lt = false;
}

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 size) {
    u8 *p = (u8 *)params;
    assert(h_client != 0);
    assert(log_n < ARRAY_SIZE(log_ev));
    struct rm_event *ev = &log_ev[log_n++];
    ev->h_object = h_object;
    ev->cmd = cmd;
    ev->size = size;
    if (size <= sizeof(ev->payload))
        memcpy(ev->payload, p, size);

    if (cmd == 0x00731369U) { /* DP_GET_CAPS */
        if (size == 64U && !mock_caps_620_ok)
            return 0x2cU; /* NV_ERR_INVALID_PARAM_STRUCT */
        if (size == 60U && !mock_caps_580_ok)
            return 0x2cU;
        u32 dsc_off = (size >= 64U) ? 0x24U : 0x20U;
        u32 fmt = 0x3U, lbuf = 5U, rbuf = 6U, prec = 1U, slices = 4U, ldepth = 13U;
        memcpy(p + 0x08, &mock_max_link_rate, 4);
        memcpy(p + 0x0c, &mock_dp_vers, 4);
        memcpy(p + 0x10, &mock_uhbr_mask, 4);
        p[0x19] = mock_fec_supported ? 1U : 0U;
        p[0x1a] = mock_phy_repeater ? 1U : 0U;
        p[0x1d] = mock_downspread ? 1U : 0U;
        p[dsc_off] = mock_dsc_supported ? 1U : 0U;
        memcpy(p + dsc_off + 0x04, &fmt, 4);
        memcpy(p + dsc_off + 0x08, &lbuf, 4);
        memcpy(p + dsc_off + 0x0c, &rbuf, 4);
        memcpy(p + dsc_off + 0x10, &prec, 4);
        memcpy(p + dsc_off + 0x14, &slices, 4);
        memcpy(p + dsc_off + 0x18, &ldepth, 4);
        return 0U;
    }
    if (cmd == 0x00731341U) { /* DP_AUXCH_CTRL */
        u32 aux_cmd = 0, addr = 0, sz_in = 0;
        assert(size == 48U);
        memcpy(&aux_cmd, p + 0x0c, 4);
        memcpy(&addr, p + 0x10, 4);
        memcpy(&sz_in, p + 0x24, 4);
        ev->arg0 = aux_cmd;
        ev->arg1 = addr;
        ev->arg2 = sz_in;
        if (mock_aux_hard_err != 0U)
            return mock_aux_hard_err;
        if (mock_aux_defer_once > 0 && addr == mock_aux_defer_addr) {
            u32 reply = 0x2U, retry = mock_aux_retry_ms, sz_out = 0U;
            u32 st = mock_aux_retry_st;
            mock_aux_defer_once--;
            memcpy(p + 0x24, &sz_out, 4);
            memcpy(p + 0x28, &reply, 4);
            memcpy(p + 0x2c, &retry, 4);
            return st;
        }
        u32 nbytes = sz_in + 1U;
        u32 reply = 0U;
        if (mock_aux_ret_zero_sz) {
            u32 sz_out = 0U;
            memcpy(p + 0x24, &sz_out, 4);
            memcpy(p + 0x28, &reply, 4);
            return 0U;
        }
        if (aux_cmd == 0x09U) { /* Native READ */
            if (addr == 0x0000eU) {
                assert(nbytes == 1U);
                if (mock_aux_0e_fail)
                    return 0x1fU;
                if (mock_aux_0e_fail_n > 0U) {
                    mock_aux_0e_fail_n--;
                    return 0x1fU;
                }
                p[0x14] = mock_dpcd_0e;
            } else if (addr == 0x00000U) {
                assert(nbytes == 16U);
                if (mock_aux_base_caps_fail_n > 0U) {
                    mock_aux_base_caps_fail_n--;
                    return 0x1fU;
                }
                memset(p + 0x14, 0, 16);
                p[0x15] = mock_dpcd_01[0];
                p[0x16] = mock_dpcd_01[1];
            } else if (addr == 0x00001U) {
                assert(nbytes == 2U);
                memcpy(p + 0x14, mock_dpcd_01, 2);
            } else if (addr == 0x02200U) {
                assert(nbytes == 16U);
                if (mock_aux_ext_caps_fail)
                    return 0x1fU;
                memset(p + 0x14, 0, 16);
                p[0x15] = mock_dpcd_2201[0];
                p[0x16] = mock_dpcd_2201[1];
            } else if (addr == 0x02201U) {
                assert(nbytes == 2U);
                if (mock_aux_ext_caps_fail)
                    return 0x1fU;
                memcpy(p + 0x14, mock_dpcd_2201, 2);
            } else if (addr == 0x02206U || addr == 0x00006U) {
                assert(nbytes == 1U);
                p[0x14] = mock_dpcd_coding;
            } else if (addr == 0x02215U) {
                assert(nbytes == 1U);
                p[0x14] = mock_dpcd_uhbr_rates;
            } else if (addr == 0xf0000U) {
                assert(nbytes == 3U);
                memset(p + 0x14, 0, 3);
                p[0x16] = mock_lttpr_byte;
            } else if (addr >= 0x00060U && addr < 0x00070U) {
                u32 off = addr - 0x00060U;
                assert(off + nbytes <= 16U);
                if (mock_aux_short_read_max > 0U && nbytes > mock_aux_short_read_max)
                    nbytes = mock_aux_short_read_max;
                memcpy(p + 0x14, mock_dpcd_60 + off, nbytes);
            } else if (addr == 0x00090U) {
                assert(nbytes == 1U);
                p[0x14] = mock_dpcd_90;
            } else {
                return 0x1fU;
            }
        } else if (aux_cmd == 0x08U) { /* Native WRITE */
            ev->arg3 = p[0x14];
            if (addr >= 0x00300U && addr < 0x00310U) {
                u32 off = addr - 0x00300U;
                assert(off + nbytes <= 16U);
                if (mock_aux_short_write_max > 0U && nbytes > mock_aux_short_write_max)
                    nbytes = mock_aux_short_write_max;
                memcpy(mock_aux_write_buf + off, p + 0x14, nbytes);
            } else if (addr == 0x00160U) {
                assert(nbytes == 1U);
                if (p[0x14] == 0x01U && mock_aux_sink_enable_lost_reply) {
                    /* Sink received DSC_ENABLE=1, but RM reply was lost! */
                    mock_sink_dsc_enable = 0x01U;
                    return 0x1fU;
                }
                if (p[0x14] == 0x00U && mock_aux_sink_disable_fail) {
                    u32 fail_reply = 0x3U, sz_out = 0U;
                    memcpy(p + 0x24, &sz_out, 4);
                    memcpy(p + 0x28, &fail_reply, 4);
                    return 0U;
                }
                mock_sink_dsc_enable = p[0x14];
            } else if (addr == 0x00120U) {
                assert(nbytes == 1U);
                if (p[0x14] == 0x00U && mock_aux_fec_ready_clear_fail) {
                    u32 fail_reply = 0x3U, sz_out = 0U;
                    memcpy(p + 0x24, &sz_out, 4);
                    memcpy(p + 0x28, &fail_reply, 4);
                    return 0U;
                }
                mock_sink_fec_ready = p[0x14];
            } else {
                return 0x1fU;
            }
        } else {
            return 0x1fU;
        }
        if (mock_aux_clamp_oversize)
            nbytes += 4U;
        memcpy(p + 0x24, &nbytes, 4);
        memcpy(p + 0x28, &reply, 4);
        return 0U;
    }
    if (cmd == 0x00731343U) { /* DP_CTRL */
        u32 dp_cmd = 0, dp_data = 0;
        assert(size == 28U);
        memcpy(&dp_cmd, p + 0x08, 4);
        memcpy(&dp_data, p + 0x0c, 4);
        ev->arg0 = dp_cmd;
        ev->arg1 = dp_data;
        if ((dp_cmd & (1U << 15)) != 0U)
            mock_sink_fec_ready = 0x01U; /* RM writes DPCD 0x120 FEC_READY before LT */
        if (mock_dp_ctrl_override_data != 0U)
            memcpy(p + 0x0c, &mock_dp_ctrl_override_data, 4);
        memcpy(p + 0x10, &mock_dp_ctrl_err, 4);
        {
            u32 st = mock_dp_ctrl_st;
            u32 retry = 0U;
            if (mock_dp_ctrl_fail_n > 0U) {
                mock_dp_ctrl_fail_n--;
                st = mock_dp_ctrl_st != 0U ? mock_dp_ctrl_st : 0x66U;
                retry = mock_dp_ctrl_retry_ms;
            }
            memcpy(p + 0x14, &retry, 4);
            return st;
        }
    }
    if (cmd == 0x0073137aU) { /* DP_CONFIGURE_FEC */
        u32 fec_dpy = 0U;
        assert(h_object == NV_KMS_H_DISP_COMMON);
        assert(size == 12U);
        memcpy(&fec_dpy, p + 0x04, 4);
        assert(fec_dpy == 0x2000U);
        ev->arg0 = p[0x08];
        ev->arg1 = fec_dpy;
        if (p[0x08] != 0U && mock_fec_cfg_fail) {
            /* Simulate lost RM reply after GPU FEC was enabled! */
            mock_gpu_fec_enabled = true;
            return 0x1fU;
        }
        if (p[0x08] == 0U && mock_fec_disable_fail)
            return 0x1fU;
        mock_gpu_fec_enabled = (p[0x08] != 0U);
        return 0U;
    }
    if (cmd == 0x00731365U) { /* DP_SET_MANUAL_DISPLAYPORT */
        assert(size == 4U);
        memcpy(&ev->arg0, p, 4);
        if (mock_manual_dp_st == 0U)
            mock_dp_manual_enabled = true;
        return mock_manual_dp_st;
    }
    if (cmd == 0x00731362U) { /* DP_CONFIG_STREAM */
        assert(size == 84U);
        if (!mock_dp_manual_enabled)
            return 0x16U; /* NV_ERR_ILLEGAL_ACTION when DP_SET_MANUAL_DISPLAYPORT was not called */
        memcpy(&ev->arg0, p + 0x0c, 4); /* dpLink */
        memcpy(&ev->arg1, p + 0x48, 4); /* tuSize */
        memcpy(&ev->arg2, p + 0x4c, 4); /* waterMark */
        memcpy(&ev->arg3, p + 0x1c, 4); /* vBlankSym */
        return mock_config_stream_fail ? 0x1fU : 0U;
    }
    if (cmd == 0x00731140U) { /* DFP_GET_INFO */
        u32 flags = (mock_dfp_phy & 0xfU) << 26;

        memcpy(p + 0x08, &flags, 4);
        return 0U;
    }
    if (cmd == 0x00731383U) { /* DP2X_LINK_TRAINING_CTRL */
        u32 lt_cmd = 0U, lt_data = 0U;
        assert(size == 24U);
        memcpy(&lt_cmd, p + 0x08, 4);
        memcpy(&lt_data, p + 0x0c, 4);
        ev->arg0 = lt_cmd;
        ev->arg1 = lt_data;
        if (mock_uhbr_fail) {
            u32 err = 1U;
            memcpy(p + 0x14, &err, 4);
            return 0x1fU;
        }
        memset(p + 0x14, 0, 4); /* err = 0 */
        return 0U;
    }
    if (cmd == 0x50700457U) { /* SET_SOR_FLUSH_MODE */
        assert(size == 20U);
        ev->arg0 = p[0x08]; /* enable */
        ev->arg1 = p[0x09]; /* bImmediate */
        if (p[0x08] != 0U && mock_flush_enter_fail)
            return 0x1fU;
        if (p[0x08] == 0U && mock_flush_exit_fail)
            return 0x1fU;
        return 0U;
    }
    return 0U;
}

static struct {
    u32 method;
    u32 data;
} pb_log[64];
static u32 pb_n;

static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put,
                            u32 method_byte_off, u32 data) {
    (void)pb;
    assert(pb_n < ARRAY_SIZE(pb_log));
    pb_log[pb_n].method = method_byte_off;
    pb_log[pb_n].data = data;
    pb_n++;
    *put += 8U;
}
"""

MOCK_PLANNER = r"""
static int mock_plan_calls;
static u8  mock_last_plan_bw;
static u8  mock_last_plan_lanes;

/* Deterministic stub mirroring Rust nv_rs_modeset_plan_dp_dsc() link-limit & budget checks
 * with distinct HBR3 (0x50500000|i) vs HBR2 (0x52500000|i) PPS payloads so fallback tests
 * verify Core receives the replanned PPS as well as the replanned watermark. */
int nv_rs_modeset_plan_dp_dsc(const u8 *dp_caps_raw, u32 dp_caps_len,
                              const u8 *sink_dpcd_60, u32 sink_dpcd_60_len,
                              const void *mode_ptr, void *out_plan_ptr) {
    const struct nv_rs_dp_dsc_mode *m = (const struct nv_rs_dp_dsc_mode *)mode_ptr;
    struct nv_rs_dp_dsc_plan *out = (struct nv_rs_dp_dsc_plan *)out_plan_ptr;
    u32 dsc_off = (dp_caps_len >= 64U) ? 0x24U : 0x20U;
    u32 gpu_rate_enum = 0U, gpu_bw = 0U, eff_bw, lanes;
    u64 fec_cap_mbps, min_dsc_mbps;

    mock_plan_calls++;
    if (!dp_caps_raw || !sink_dpcd_60 || !m || !out || sink_dpcd_60_len < 16U)
        return -22;
    mock_last_plan_bw = m->sink_max_link_bw;
    mock_last_plan_lanes = m->sink_max_lanes;
    if (dp_caps_len < 60U || dp_caps_raw[dsc_off] == 0 || dp_caps_raw[0x19] == 0)
        return -95;
    if ((sink_dpcd_60[0] & 1U) == 0 || (m->sink_fec_cap & 1U) == 0)
        return -95;
    if (m->core_class < 0xc57dU)
        return -95;

    memcpy(&gpu_rate_enum, dp_caps_raw + 0x08, 4);
    switch (gpu_rate_enum & 0x7U) {
    case 1U: gpu_bw = 0x06U; break;
    case 2U: gpu_bw = 0x0aU; break;
    case 3U: gpu_bw = 0x14U; break;
    case 4U: gpu_bw = 0x1eU; break;
    default: return -95;
    }
    if (m->sink_max_link_bw != 0x06U && m->sink_max_link_bw != 0x0aU &&
        m->sink_max_link_bw != 0x14U && m->sink_max_link_bw != 0x1eU)
        return -95;
    lanes = m->sink_max_lanes & 0x1fU;
    if (lanes == 8U)
        lanes = 4U;
    if (lanes != 1U && lanes != 2U && lanes != 4U)
        return -95;

    eff_bw = (m->sink_max_link_bw < gpu_bw) ? m->sink_max_link_bw : gpu_bw;
    /* Check minimum 8 bpp DSC bandwidth fits within ~97% FEC link capacity. */
    fec_cap_mbps = ((u64)eff_bw * 216ULL * (u64)lanes * 97ULL) / 100ULL;
    min_dsc_mbps = (m->pclk_hz * 8ULL + 999999ULL) / 1000000ULL;
    if (min_dsc_mbps > fec_cap_mbps)
        return -34;

    memset(out, 0, sizeof(*out));
    out->dsc_enabled = 1U;
    out->dual_mode = m->dual_mode ? 1U : 0U;
    out->bpp_x16 = (m->pclk_hz > 2000000000ULL) ? 170U :
                   ((eff_bw == 0x14U && lanes == 4U) ? 208U : 288U);
    out->slice_count = 4U;
    out->slice_width = m->hactive / 4U;
    out->slice_height = m->vactive;
    out->slice_count_mask = (1U << 3);
    out->link_bw = eff_bw;
    out->lane_count = lanes;
    out->tu_size = 64U;
    out->watermark = (eff_bw == 0x14U) ? 26U : 20U;
    out->hblank_sym = 24U;
    out->vblank_sym = (lanes == 2U) ? 600U : 1208U;
    out->dsc_ctrl_val = (m->bpc == 10U) ? 0x00000231U : 0x000000b1U;
    out->dsc_pps_ctrl_val = (m->core_class >= 0xc97dU) ? 0x000000fbU : 0x0000007dU;
    out->dsc_pps_head_val = 0x007f1000U;
    for (u32 i = 0; i < 32U; i++)
        out->pps[i] = ((eff_bw == 0x14U) ? 0x52500000U : 0x50500000U) | i;
    return 0;
}
"""

TEST_MAIN = r"""
static void clear_rm_log(void) {
    memset(log_ev, 0, sizeof(log_ev));
    log_n = 0;
    sleep_calls = 0;
    last_sleep_ms = 0;
}

/* Probe/hotplug fill the cache. Training and atomic_check only read it. */
static void seed_dp_sink(struct nv_rs_kms_device *dev, u32 dpy) {
    u32 gen = kms_dp_sink_begin_obs(dev, dpy);

    kms_dp_refresh_sink_caps_gsp(dev, dpy, true, gen);
    clear_rm_log();
}

int c_test_main(void) {
    /* 0. Verify C/Rust FFI struct ABI sizes & offsets. */
    assert(sizeof(struct nv_rs_dp_dsc_mode) == 40U);
    assert(sizeof(struct nv_rs_dp_dsc_plan) == 192U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, pclk_hz) == 0U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, core_class) == 8U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, hactive) == 12U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, htotal) == 16U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, vactive) == 20U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, bpc) == 24U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, override_bpp_x16) == 28U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, sink_fec_cap) == 32U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, dual_mode) == 33U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, sink_max_link_bw) == 34U);
    assert(offsetof(struct nv_rs_dp_dsc_mode, sink_max_lanes) == 35U);
    assert(offsetof(struct nv_rs_dp_dsc_plan, pps) == 64U);

    struct nv_rs_kms_device dev;
    struct nv_rs_dp_dsc_plan plan;
    struct nv_rs_kms_mode_timings m_27gl850 = {
        .pixel_clock_khz = 568720U, .hdisplay = 2560U, .htotal = 2640U, .vdisplay = 1440U, .vtotal = 1496U
    };
    struct nv_rs_kms_mode_timings m_4k60 = {
        .pixel_clock_khz = 533250U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
    };
    struct nv_rs_kms_mode_timings m_1ghz = {
        .pixel_clock_khz = 1000000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
    };
    struct nv_rs_kms_mode_timings m_4k240 = {
        .pixel_clock_khz = 2331750U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2429U
    };
    struct nv_rs_kms_mode_timings m_4k144 = {
        .pixel_clock_khz = 1269000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
    };

    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0xc1d00000U;
    dev.caps.core_channel_class = 0xc77dU;
    dev.commit_lock.held = true; /* training runs inside kms_commit_head() */

    /* 1. Pure uncompressed bypass (<= 25,764 Mbps on 4L HBR3 with 0.6% downspread):
     * 27GL850 1440p144 leaves dp_manual_enabled=false and uses RM automatic watermarks. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_plan_calls = 0;
    assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_27gl850, 568720000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 0U);
    assert(mock_plan_calls == 0);
    assert(!dev.dp_manual_enabled && !mock_dp_manual_enabled);
    /* Empty cache is fake HBR3. Training reads it and issues no AUX:
     * DP_GET_CAPS(64B) -> FLUSH(1) -> DP_CTRL(HBR2) -> FLUSH(0). */
    assert(log_n == 4U);
    assert(log_ev[0].cmd == NV0073_CMD_DP_GET_CAPS && log_ev[0].size == 64U);
    assert(log_ev[1].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[1].arg0 == 1U);
    assert(log_ev[2].cmd == NV0073_CMD_DP_CTRL && log_ev[2].arg0 == 0x83U && log_ev[2].arg1 == 0x1404U);
    assert(log_ev[3].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[3].arg0 == 0U && log_ev[3].arg1 == 1U);

    /* Uncompressed Core DSC push on Ada (C77D): emits only CONTROL=0 & PPS_CTRL=0. */
    pb_n = 0;
    dev.core_put = 0;
    kms_hw_push_dsc_core(&dev, 0x2000U, &plan);
    assert(pb_n == 2U);
    assert(pb_log[0].method == 0x22d4U && pb_log[0].data == 0U);
    assert(pb_log[1].method == 0x22d8U && pb_log[1].data == 0U);

    /* 2. Dell AW3225QF 4K@240Hz 10bpc on Ada C77D (DP_B). The AUX BUSY_RETRY is on the
     * probe-time 0x60 read; training itself issues no AUX until DSC_ENABLE. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_aux_defer_once = 1;
    mock_aux_retry_st = NV_ERR_BUSY_RETRY;
    mock_aux_retry_ms = 7U;
    mock_plan_calls = 0;
    {
        u32 gen = kms_dp_sink_begin_obs(&dev, 0x2000U);

        kms_dp_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen);
    }
    assert(sleep_calls == 1U && last_sleep_ms == 7U);
    clear_rm_log();
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                 &m_4k240, 2331750000ULL, true, false, &plan));
    assert(plan.dsc_enabled == 1U);
    assert(plan.bpp_x16 == 170U);
    assert(plan.slice_count == 4U);
    assert(plan.link_bw == 0x1eU && plan.lane_count == 4U);
    assert(plan.tu_size == 64U && plan.watermark == 20U);
    assert(plan.dsc_ctrl_val == 0x00000231U);
    assert(plan.dsc_pps_ctrl_val == 0x0000007dU);
    assert(plan.dsc_pps_head_val == 0x007f1000U);
    assert(mock_sink_dsc_enable == 0x01U && mock_sink_fec_ready == 0x01U);
    assert(dev.dp_manual_enabled && mock_dp_manual_enabled);
    assert(dev.dsc_teardown_sink_mask == 0x2000U);
    assert(dev.dsc_teardown_fec_mask == 0x2000U);
    assert(dev.dsc_teardown_fec_ready_mask == 0x2000U);
    assert(mock_plan_calls == 1);
    assert(sleep_calls == 0U);
    /* 0:CAPS, 1:MANUAL, 2:FLUSH(1), 3:DP_CTRL(0x8083, 0x1e04), 4:FEC(1),
     * 5:FLUSH(0), 6:AUX WRITE 0x160=1, 7:DP_CONFIG_STREAM(DP_B). */
    assert(log_n == 8U);
    assert(log_ev[0].cmd == NV0073_CMD_DP_GET_CAPS && log_ev[0].size == 64U);
    assert(log_ev[1].cmd == NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT && log_ev[1].size == 4U);
    assert(log_ev[2].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[2].arg0 == 1U);
    assert(log_ev[3].cmd == NV0073_CMD_DP_CTRL && log_ev[3].arg0 == 0x8083U && log_ev[3].arg1 == 0x1e04U);
    assert(log_ev[4].cmd == NV0073_CMD_DP_CONFIGURE_FEC && log_ev[4].arg0 == 1U);
    assert(log_ev[5].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[5].arg0 == 0U && log_ev[5].arg1 == 1U);
    assert(log_ev[6].cmd == NV0073_CMD_DP_AUXCH_CTRL && log_ev[6].arg0 == 0x08U && log_ev[6].arg1 == 0x160U && log_ev[6].arg3 == 1U);
    assert(log_ev[7].cmd == NV0073_CMD_DP_CONFIG_STREAM && log_ev[7].arg0 == 1U && log_ev[7].arg1 == 64U && log_ev[7].arg2 == 20U && log_ev[7].arg3 == 1208U);
    assert(log_ev[7].payload[0x10] == 1U && log_ev[7].payload[0x11] == 0U && log_ev[7].payload[0x44] == 1U);

    /* AUX retries & short-read/write chunk loop (ctrl0073dp.h:113):
     * NV_ERR_TIMEOUT_RETRY (0x66) honors retryTimeMs=9; plain NV_ERR_TIMEOUT (0x65)
     * retries (stock dp_evoadapter.cpp:1152-1164); terminal error 0x1f stops on attempt 1. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_aux_defer_once = 1;
    mock_aux_retry_st = NV_ERR_TIMEOUT_RETRY;
    mock_aux_retry_ms = 9U;
    u8 aux_buf[16];
    mutex_lock(&dev.dp_aux_lock[13]); /* the transfers below run inside one sequence */
    assert(kms_dp_aux_transfer_gsp(&dev, 0x2000U, 0x00060U, aux_buf, 16U, false));
    assert(sleep_calls == 1U && last_sleep_ms == 9U && log_n == 2U);

    reset_mock();
    mock_aux_defer_once = 1;
    mock_aux_retry_st = NV_ERR_TIMEOUT;
    mock_aux_retry_ms = 0U;
    assert(kms_dp_aux_transfer_gsp(&dev, 0x2000U, 0x00060U, aux_buf, 16U, false));
    assert(log_n == 2U && sleep_calls == 0U);

    reset_mock();
    mock_aux_hard_err = 0x1fU;
    assert(!kms_dp_aux_transfer_gsp(&dev, 0x2000U, 0x00060U, aux_buf, 16U, false));
    assert(log_n == 2U && sleep_calls == 0U);
    assert(log_ev[0].cmd == NV0073_CMD_DP_AUXCH_CTRL);
    assert(log_ev[1].cmd == NV0073_CMD_SYSTEM_GET_CONNECT_STATE);

    /* Short-read chunking: 16B read split into 4+4+4+4 bytes advances cur_addr & reassembles. */
    reset_mock();
    memset(aux_buf, 0, sizeof(aux_buf));
    mock_aux_short_read_max = 4U;
    assert(kms_dp_aux_transfer_gsp(&dev, 0x2000U, 0x00060U, aux_buf, 16U, false));
    assert(log_n == 4U);
    assert(log_ev[0].arg1 == 0x60U && log_ev[0].arg2 == 15U);
    assert(log_ev[1].arg1 == 0x64U && log_ev[1].arg2 == 11U);
    assert(log_ev[2].arg1 == 0x68U && log_ev[2].arg2 == 7U);
    assert(log_ev[3].arg1 == 0x6cU && log_ev[3].arg2 == 3U);
    assert(memcmp(aux_buf, mock_dpcd_60, 16U) == 0);

    /* Short-read 5B chunks + mid-chunk NV_ERR_BUSY_RETRY on 0x65. */
    reset_mock();
    memset(aux_buf, 0, sizeof(aux_buf));
    mock_aux_short_read_max = 5U;
    mock_aux_defer_once = 1U;
    mock_aux_defer_addr = 0x00065U;
    mock_aux_retry_st = NV_ERR_BUSY_RETRY;
    mock_aux_retry_ms = 4U;
    assert(kms_dp_aux_transfer_gsp(&dev, 0x2000U, 0x00060U, aux_buf, 16U, false));
    assert(log_n == 5U && sleep_calls == 1U && last_sleep_ms == 4U);
    assert(log_ev[0].arg1 == 0x60U && log_ev[1].arg1 == 0x65U && log_ev[2].arg1 == 0x65U);
    assert(log_ev[3].arg1 == 0x6aU && log_ev[4].arg1 == 0x6fU);
    assert(memcmp(aux_buf, mock_dpcd_60, 16U) == 0);

    /* Oversized sz_out is clamped to chunk without overwriting trailing caller bytes. */
    reset_mock();
    {
        u8 guarded[6] = { 0, 0, 0, 0, 0xa5U, 0x5aU };
        mock_aux_clamp_oversize = true;
        assert(kms_dp_aux_transfer_gsp(&dev, 0x2000U, 0x00060U, guarded, 4U, false));
        assert(memcmp(guarded, mock_dpcd_60, 4U) == 0);
        assert(guarded[4] == 0xa5U && guarded[5] == 0x5aU);
    }

    /* Zero-byte ACK (sz_out == 0) exhausts 5 retries and returns false. */
    reset_mock();
    mock_aux_ret_zero_sz = true;
    assert(!kms_dp_aux_transfer_gsp(&dev, 0x2000U, 0x00060U, aux_buf, 4U, false));
    assert(log_n == 6U);
    assert(log_ev[5].cmd == NV0073_CMD_SYSTEM_GET_CONNECT_STATE);

    /* Short-write chunking: 4-byte write split into 2+2 bytes advances cur_addr & payload. */
    reset_mock();
    {
        u8 wr_data[4] = { 0x11U, 0x22U, 0x33U, 0x44U };
        mock_aux_short_write_max = 2U;
        assert(kms_dp_aux_transfer_gsp(&dev, 0x2000U, 0x00300U, wr_data, 4U, true));
        assert(log_n == 2U);
        assert(log_ev[0].arg1 == 0x300U && log_ev[0].arg2 == 3U);
        assert(log_ev[1].arg1 == 0x302U && log_ev[1].arg2 == 1U);
        assert(memcmp(mock_aux_write_buf, wr_data, 4U) == 0);
    }
    mutex_unlock(&dev.dp_aux_lock[13]);

    /* Verify Core DSC push on Ada head 1 (hbase=0x2400): 35 push1 calls = 280 bytes. */
    pb_n = 0;
    dev.core_put = 0;
    kms_hw_push_dsc_core(&dev, 0x2400U, &plan);
    assert(pb_n == 35U && dev.core_put == 280U);
    assert(pb_log[0].method == 0x26d4U && pb_log[0].data == 0x00000231U);
    assert(pb_log[1].method == 0x26d8U && pb_log[1].data == 0x0000007dU);
    for (u32 i = 0; i < 32U; i++) {
        assert(pb_log[2U + i].method == 0x26e0U + i * 4U);
        assert(pb_log[2U + i].data == (0x50500000U | i));
    }
    assert(pb_log[34].method == 0x26dcU && pb_log[34].data == 0x007f1000U);

    /* 3. R580 60-byte DP_GET_CAPS fallback when 64-byte fails (4K@144Hz 8bpc). */
    reset_mock();
    reset_dev_masks(&dev);
    mock_caps_620_ok = false;
    seed_dp_sink(&dev, 0x2000U);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_4k144, 1269000000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 1U && plan.dsc_ctrl_val == 0x000000b1U);
    assert(log_ev[0].cmd == NV0073_CMD_DP_GET_CAPS && log_ev[0].size == 64U);
    assert(log_ev[1].cmd == NV0073_CMD_DP_GET_CAPS && log_ev[1].size == 60U);
    assert(dev.dp_manual_enabled);

    /* 4. Switch from DSC -> uncompressed (4K@60Hz): tears down DPCD 0x160, GPU FEC, and DPCD 0x120 first,
     * reuses cached dp_manual_enabled without re-sending 0x00731365, and issues uncompressed DP_CONFIG_STREAM. */
    reset_mock();
    mock_dp_manual_enabled = dev.dp_manual_enabled;
    mock_sink_dsc_enable = 0x01U;
    mock_sink_fec_ready = 0x01U;
    kms_dp_mark_dsc_cleanup(&dev, 0x2000U, 0x2000U, 0x2000U);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                 &m_4k60, 533250000ULL, false, true /* prev_dsc */, &plan));
    assert(plan.dsc_enabled == 0U);
    assert(mock_sink_dsc_enable == 0x00U && mock_sink_fec_ready == 0x00U);
    assert(kms_dp_pending_dsc_mask(&dev) == 0U);
    /* 0:CAPS, 1:AUX W 0x160=0, 2:FEC(0), 3:AUX W 0x120=0, 4:FLUSH(1), 5:DP_CTRL, 6:FLUSH(0), 7:DP_CONFIG_STREAM */
    assert(log_n == 8U);
    assert(log_ev[1].cmd == NV0073_CMD_DP_AUXCH_CTRL && log_ev[1].arg0 == 0x08U && log_ev[1].arg1 == 0x160U && log_ev[1].arg3 == 0U);
    assert(log_ev[2].cmd == NV0073_CMD_DP_CONFIGURE_FEC && log_ev[2].arg0 == 0U);
    assert(log_ev[3].cmd == NV0073_CMD_DP_AUXCH_CTRL && log_ev[3].arg0 == 0x08U && log_ev[3].arg1 == 0x120U && log_ev[3].arg3 == 0U);
    assert(log_ev[4].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[4].arg0 == 1U);
    assert(log_ev[5].cmd == NV0073_CMD_DP_CTRL && log_ev[5].arg0 == 0x83U);
    assert(log_ev[6].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[6].arg0 == 0U);
    assert(log_ev[7].cmd == NV0073_CMD_DP_CONFIG_STREAM && log_ev[7].arg0 == 1U && log_ev[7].arg1 == 64U);

    /* 5. Abort DSC setup immediately when SOR flush entry fails (no DP_CTRL or flush exit). */
    reset_mock();
    reset_dev_masks(&dev);
    seed_dp_sink(&dev, 0x2000U);
    mock_flush_enter_fail = true;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                  &m_4k240, 2331750000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 0U && kms_dp_pending_dsc_mask(&dev) == 0U);
    /* 0:CAPS, 1:DP_SET_MANUAL_DISPLAYPORT, 2:FLUSH(1 -> fail). */
    assert(log_n == 3U);
    assert(log_ev[1].cmd == NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT);
    assert(log_ev[2].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[2].arg0 == 1U);

    /* 6. Rollback when DP_CTRL returns ERR_ENABLE_FEC (0x80): flush exits and DPCD 0x120 cleared. */
    reset_mock();
    reset_dev_masks(&dev);
    seed_dp_sink(&dev, 0x2000U);
    mock_dp_ctrl_err = NV0073_DP_ERR_ENABLE_FEC;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                  &m_4k240, 2331750000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 0U);
    assert(mock_sink_dsc_enable == 0x00U && mock_sink_fec_ready == 0x00U);
    assert(kms_dp_pending_dsc_mask(&dev) == 0U);
    /* 0:CAPS, 1:MANUAL, 2:FLUSH(1), 3:DP_CTRL, 4:DP_CTRL(fb), 5:FLUSH(0), 6:AUX W 0x120=0 */
    assert(log_n == 7U);
    assert(log_ev[5].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[5].arg0 == 0U);
    assert(log_ev[6].cmd == NV0073_CMD_DP_AUXCH_CTRL && log_ev[6].arg0 == 0x08U && log_ev[6].arg1 == 0x120U && log_ev[6].arg3 == 0U);

    /* 7. Failed rollback on DP_CONFIG_STREAM preserves pending sink teardown bit & retries cleanly. */
    reset_mock();
    reset_dev_masks(&dev);
    seed_dp_sink(&dev, 0x2000U);
    mock_config_stream_fail = true;
    mock_aux_sink_disable_fail = true;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                  &m_4k240, 2331750000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 0U);
    assert(mock_sink_dsc_enable == 0x01U && mock_sink_fec_ready == 0x00U);
    assert(dev.dsc_teardown_sink_mask == 0x2000U);
    assert(dev.dsc_teardown_fec_mask == 0U && dev.dsc_teardown_fec_ready_mask == 0U);

    reset_mock();
    mock_dp_manual_enabled = dev.dp_manual_enabled;
    mock_sink_dsc_enable = 0x01U;
    mock_aux_sink_disable_fail = true;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                  &m_4k60, 533250000ULL, false, false, &plan));
    assert(dev.dsc_teardown_sink_mask == 0x2000U);

    reset_mock();
    mock_dp_manual_enabled = dev.dp_manual_enabled;
    mock_sink_dsc_enable = 0x01U;
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                 &m_4k60, 533250000ULL, false, false, &plan));
    assert(mock_sink_dsc_enable == 0x00U && kms_dp_pending_dsc_mask(&dev) == 0U);
    /* 0:CAPS, 1:AUX W 0x160=0, 2:FLUSH(1), 3:DP_CTRL, 4:FLUSH(0), 5:DP_CONFIG_STREAM */
    assert(log_n == 6U);
    assert(log_ev[1].cmd == NV0073_CMD_DP_AUXCH_CTRL && log_ev[1].arg0 == 0x08U && log_ev[1].arg1 == 0x160U && log_ev[1].arg3 == 0U);
    assert(log_ev[2].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[2].arg0 == 1U);
    assert(log_ev[5].cmd == NV0073_CMD_DP_CONFIG_STREAM);

    /* 8. Extended Receiver Caps (DPCD 0x0000E bit 7 -> 0x02201..0x02202) vs base block.
     * Sink advertises HBR2 in base 0x00001 and HBR3 in extended 0x02201: 1 GHz 8bpc (24 Gbps)
     * must use extended HBR3 uncompressed (25.764 Gbps), NOT force HBR2 DSC! */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dpcd_0e = 0x80U;         /* EXTENDED_RECEIVER_CAPABILITY_FIELD_PRESENT */
    mock_dpcd_01[0] = 0x14U;      /* Base block: HBR2 */
    mock_dpcd_01[1] = 0x84U;
    mock_dpcd_2201[0] = 0x1eU;    /* Extended block: HBR3 */
    mock_dpcd_2201[1] = 0x84U;
    mock_plan_calls = 0;
    {
        u32 gen = kms_dp_sink_begin_obs(&dev, 0x2000U);

        kms_dp_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen);
    }
    {
        bool saw_ext = false;
        for (u32 i = 0U; i < log_n; i++) {
            if (log_ev[i].cmd == NV0073_CMD_DP_AUXCH_CTRL && log_ev[i].arg1 == 0x2200U)
                saw_ext = true;
        }
        assert(saw_ext);
        for (u32 i = 0U; i < log_n; i++) {
            if (log_ev[i].cmd != NV0073_CMD_DP_AUXCH_CTRL)
                continue;
            assert(log_ev[i].arg1 != 0x00000U && log_ev[i].arg1 != 0x00001U);
            assert(log_ev[i].arg1 != 0x02201U);
        }
        assert(dev.dp_sink[13].state == KMS_DP_SINK_LIVE);
        assert(dev.dp_sink[13].bw == 0x1eU && dev.dp_sink[13].lanes == 4U);
    }
    clear_rm_log();
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_1ghz, 1000000000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 0U && mock_plan_calls == 0);
    assert(!dev.dp_manual_enabled);
    assert(log_n == 4U);
    assert(log_ev[0].cmd == NV0073_CMD_DP_GET_CAPS);
    assert(log_ev[2].cmd == NV0073_CMD_DP_CTRL && log_ev[2].arg1 == 0x1e04U);
    for (u32 i = 0U; i < log_n; i++)
        assert(log_ev[i].cmd != NV0073_CMD_DP_AUXCH_CTRL);

    /* 8b. Extended block failure installs fake HBR3 x4. It must not keep the base
     * 2-lane caps. 4K60 10bpc fits HBR2 x4, so training is uncompressed 0x1404. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dpcd_0e = 0x80U;
    mock_dpcd_01[0] = 0x1eU;
    mock_dpcd_01[1] = 0x82U; /* base would be 2-lane HBR3 */
    mock_aux_ext_caps_fail = true;
    seed_dp_sink(&dev, 0x2000U);
    assert(dev.dp_sink[13].state == KMS_DP_SINK_FAKE);
    assert(dev.dp_sink[13].bw == 0x1eU && dev.dp_sink[13].lanes == 4U);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_4k60, 533250000ULL, true, false, &plan));
    assert(plan.dsc_enabled == 0U);
    assert(log_ev[2].cmd == NV0073_CMD_DP_CTRL && log_ev[2].arg1 == 0x1404U);

    /* Sink that does NOT advertise extended caps (0x0000E[7]==0) still uses base-only path cleanly. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dpcd_0e = 0x00U;
    mock_dpcd_01[0] = 0x1eU;
    mock_dpcd_01[1] = 0x82U;
    mock_aux_ext_caps_fail = true;
    seed_dp_sink(&dev, 0x2000U);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_4k60, 533250000ULL, true, false, &plan));
    assert(plan.dsc_enabled == 1U && plan.link_bw == 0x1eU && plan.lane_count == 2U);

    /* 8c. Sink DSC enable write with lost RM reply still arms & rolls back DPCD 0x160=0! */
    reset_mock();
    reset_dev_masks(&dev);
    seed_dp_sink(&dev, 0x2000U);
    mock_aux_sink_enable_lost_reply = true;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                  &m_4k240, 2331750000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 0U);
    assert(!mock_gpu_fec_enabled && mock_sink_dsc_enable == 0x00U && mock_sink_fec_ready == 0x00U);
    assert(kms_dp_pending_dsc_mask(&dev) == 0U);

    /* 8d. Failed GPU FEC enable (lost RM reply) still rolls back DP_CONFIGURE_FEC(0) & DPCD 0x120=0! */
    reset_mock();
    reset_dev_masks(&dev);
    seed_dp_sink(&dev, 0x2000U);
    mock_fec_cfg_fail = true;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                  &m_4k240, 2331750000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 0U);
    assert(!mock_gpu_fec_enabled && mock_sink_dsc_enable == 0x00U && mock_sink_fec_ready == 0x00U);
    assert(kms_dp_pending_dsc_mask(&dev) == 0U);
    /* 0:CAPS, 1:MANUAL, 2:FLUSH(1), 3:DP_CTRL, 4:FEC(1 -> fail),
     * 5:FLUSH(0), 6:FEC(0 rollback), 7:AUX W 0x120=0 */
    assert(log_n == 8U);
    assert(log_ev[4].cmd == NV0073_CMD_DP_CONFIGURE_FEC && log_ev[4].arg0 == 1U);
    assert(log_ev[5].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[5].arg0 == 0U);
    assert(log_ev[6].cmd == NV0073_CMD_DP_CONFIGURE_FEC && log_ev[6].arg0 == 0U);
    assert(log_ev[7].cmd == NV0073_CMD_DP_AUXCH_CTRL && log_ev[7].arg0 == 0x08U &&
           log_ev[7].arg1 == 0x120U && log_ev[7].arg3 == 0U);

    /* Refreshing disconnected ports installs fake caps without probing or logging. */
    reset_mock();
    reset_dev_masks(&dev);
    dpcd_caps_logs = 0;
    for (u32 repeat = 0; repeat < 2; repeat++) {
        for (u32 bit = 12; bit <= 13; bit++) {
            u32 id = 1U << bit;
            u32 gen = kms_dp_sink_begin_obs(&dev, id);
            kms_dp_refresh_sink_caps_gsp(&dev, id, false, gen);
            assert(dev.dp_sink[bit].state == KMS_DP_SINK_FAKE);
        }
    }
    assert(log_n == 0U && dpcd_caps_logs == 0U);
    /* 8e. Failed DPCD 0x0000E at refresh installs fake DPCD. The AUX hard fail
     * queries GET_CONNECT_STATE. Training then uses the fake HBR3 ceiling, not
     * the unread base HBR2 bytes. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dsc_supported = false;
    mock_dpcd_01[0] = 0x14U; /* Base block: HBR2 */
    mock_dpcd_01[1] = 0x84U;
    mock_dpcd_2201[0] = 0x1eU;
    mock_dpcd_2201[1] = 0x84U;
    mock_aux_0e_fail = true;
    {
        u32 gen = kms_dp_sink_begin_obs(&dev, 0x2000U);

        kms_dp_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen);
    }
    assert(dev.dp_sink[13].state == KMS_DP_SINK_FAKE);
    assert(dpcd_caps_logs == 1U);
    /* Stock notifyHPD(true) runs 1 initial read + 3 faultyRetries = 4 attempts (8 log events). */
    assert(log_n == 8U && log_ev[0].arg1 == 0x0eU);
    assert(log_ev[1].cmd == NV0073_CMD_SYSTEM_GET_CONNECT_STATE);
    assert(log_ev[6].arg1 == 0x0eU && log_ev[7].cmd == NV0073_CMD_SYSTEM_GET_CONNECT_STATE);

    /* Transient 0x0e failure for 3 attempts recovers on attempt 4 to live HBR2 x4 (not fake HBR3). */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dsc_supported = false;
    mock_dpcd_01[0] = 0x14U;
    mock_dpcd_01[1] = 0x84U;
    mock_aux_0e_fail_n = 3U;
    {
        u32 gen = kms_dp_sink_begin_obs(&dev, 0x2000U);

        kms_dp_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen);
    }
    assert(mock_aux_0e_fail_n == 0U);
    assert(dev.dp_sink[13].state == KMS_DP_SINK_LIVE);
    assert(dev.dp_sink[13].bw == 0x14U && dev.dp_sink[13].lanes == 4U);

    /* Transient 0x0000 primary block failure for 3 attempts recovers on attempt 4 to live HBR2 x4. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dsc_supported = false;
    mock_dpcd_01[0] = 0x14U;
    mock_dpcd_01[1] = 0x84U;
    mock_aux_base_caps_fail_n = 3U;
    {
        u32 gen = kms_dp_sink_begin_obs(&dev, 0x2000U);

        kms_dp_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen);
    }
    assert(mock_aux_base_caps_fail_n == 0U);
    assert(dev.dp_sink[13].state == KMS_DP_SINK_LIVE);
    assert(dev.dp_sink[13].bw == 0x14U && dev.dp_sink[13].lanes == 4U);

    /* Asleep D3 sink preserves its live slot immediately after 1 failed read (no extra retries). */
    clear_rm_log();
    dev.dp_link_down_mask = 0x2000U;
    mock_aux_0e_fail = true;
    {
        u32 gen = kms_dp_sink_begin_obs(&dev, 0x2000U);

        kms_dp_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen);
    }
    assert(dev.dp_sink[13].state == KMS_DP_SINK_LIVE && dev.dp_sink[13].bw == 0x14U);
    assert(log_n == 2U && log_ev[0].arg1 == 0x0eU && log_ev[1].cmd == NV0073_CMD_SYSTEM_GET_CONNECT_STATE);
    dev.dp_link_down_mask = 0U;
    reset_mock();
    reset_dev_masks(&dev);
    mock_dsc_supported = false;
    mock_dpcd_01[0] = 0x14U;
    mock_dpcd_01[1] = 0x84U;
    mock_aux_0e_fail = true;
    mock_plan_calls = 0;
    seed_dp_sink(&dev, 0x2000U);
    assert(dev.dp_sink[13].state == KMS_DP_SINK_FAKE);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_1ghz, 1000000000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 0U && mock_plan_calls == 0);
    /* Fake HBR3, no AUX during train: CAPS, FLUSH(1), DP_CTRL(0x1e04), FLUSH(0). */
    assert(log_n == 4U);
    assert(log_ev[1].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[1].arg0 == 1U);
    assert(log_ev[2].cmd == NV0073_CMD_DP_CTRL && log_ev[2].arg1 == 0x1e04U);

    /* 8f. A failed caps read installs fake HBR3 and still trains 4K60 uncompressed.
     * A successful read of rate/lanes 0x00/0x00 is live HBR x 0 lanes (stock's unknown
     * rate is HBR; lane 0 is valid) and does not fit 4K60. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_aux_hard_err = 0x1fU;
    seed_dp_sink(&dev, 0x2000U);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_4k60, 533250000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 0U);
    assert(log_ev[2].cmd == NV0073_CMD_DP_CTRL && log_ev[2].arg1 == 0x1404U);
    reset_mock();
    reset_dev_masks(&dev);
    mock_aux_hard_err = 0x1fU;
    seed_dp_sink(&dev, 0x2000U);
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_4k240, 2331750000ULL, false, false, &plan));
    reset_mock();
    reset_dev_masks(&dev);
    mock_dpcd_01[0] = 0x00U;
    mock_dpcd_01[1] = 0x00U;
    seed_dp_sink(&dev, 0x2000U);
    assert(dev.dp_sink[13].state == KMS_DP_SINK_LIVE);
    assert(dev.dp_sink[13].bw == 0x0aU && dev.dp_sink[13].lanes == 0U);
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_4k60, 533250000ULL, false, false, &plan));
    reset_mock();
    reset_dev_masks(&dev);
    mock_dpcd_01[0] = 0x00U;
    mock_dpcd_01[1] = 0x00U;
    seed_dp_sink(&dev, 0x2000U);
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_4k240, 2331750000ULL, false, false, &plan));

    /* With 0x0000E bit 7 clear (or GPU capped to HBR2), 1 GHz 8bpc selects HBR2 DSC. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_max_link_rate = 3U; /* HBR2 GPU */
    mock_plan_calls = 0;
    seed_dp_sink(&dev, 0x2000U);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_1ghz, 1000000000ULL, false, false, &plan));
    assert(plan.dsc_enabled == 1U && plan.link_bw == 0x14U && plan.lane_count == 4U);
    assert(mock_plan_calls == 1);

    /* 9. 2-lane HBR3 sink triggers 2-lane DSC for 4K@60Hz 10bpc (15,998 > 12,882 Mbps). */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dpcd_01[0] = 0x1e;
    mock_dpcd_01[1] = 0x82; /* 2 lanes */
    mock_plan_calls = 0;
    seed_dp_sink(&dev, 0x2000U);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_4k60, 533250000ULL, true, false, &plan));
    assert(plan.dsc_enabled == 1U && plan.link_bw == 0x1eU && plan.lane_count == 2U);
    assert(mock_last_plan_lanes == 2U);
    assert(log_ev[3].cmd == NV0073_CMD_DP_CTRL && log_ev[3].arg1 == 0x1e02U);

    /* 10. DP_CTRL fallback to HBR2 replans BOTH PPS and watermark (verify Core receives HBR2 PPS!). */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dp_ctrl_override_data = 0x1404U; /* RM trained 4L HBR2 instead of requested 4L HBR3 */
    mock_plan_calls = 0;
    seed_dp_sink(&dev, 0x2000U);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_4k144, 1269000000ULL, false, false, &plan));
    assert(mock_plan_calls == 2); /* Initial HBR3 plan + replan for trained HBR2 */
    assert(mock_last_plan_bw == 0x14U && mock_last_plan_lanes == 4U);
    assert(plan.dsc_enabled == 1U && plan.link_bw == 0x14U && plan.lane_count == 4U);
    assert(plan.watermark == 26U);
    assert(plan.pps[0] == 0x52500000U && plan.pps[31] == 0x5250001fU);
    assert(log_ev[7].cmd == NV0073_CMD_DP_CONFIG_STREAM && log_ev[7].arg2 == 26U);
    pb_n = 0;
    dev.core_put = 0;
    kms_hw_push_dsc_core(&dev, 0x2000U, &plan);
    assert(pb_n == 35U);
    for (u32 i = 0; i < 32U; i++) {
        assert(pb_log[2U + i].method == 0x22e0U + i * 4U);
        assert(pb_log[2U + i].data == (0x52500000U | i)); /* HBR2 PPS, NOT HBR3 0x50500000! */
    }

    /* 11. DP_CTRL fallback to unfeasible HBR2 for 4K@240Hz aborts AND clears Sink DPCD 0x120 FEC_READY;
     * if 0x120 clear fails, dsc_teardown_fec_ready_mask stays pending and retries before link reuse! */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dp_ctrl_override_data = 0x1404U;
    mock_plan_calls = 0;
    seed_dp_sink(&dev, 0x2000U);
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_4k240, 2331750000ULL, false, false, &plan));
    assert(mock_plan_calls == 2);
    assert(plan.dsc_enabled == 0U && mock_sink_dsc_enable == 0U && mock_sink_fec_ready == 0U);
    assert(kms_dp_pending_dsc_mask(&dev) == 0U);
    /* 0:CAPS, 1:MANUAL, 2:FLUSH(1), 3:DP_CTRL, 4:FLUSH(0), 5:AUX W 0x120=0 */
    assert(log_n == 6U);
    assert(log_ev[4].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[4].arg0 == 0U);
    assert(log_ev[5].cmd == NV0073_CMD_DP_AUXCH_CTRL && log_ev[5].arg0 == 0x08U && log_ev[5].arg1 == 0x120U && log_ev[5].arg3 == 0U);

    reset_mock();
    reset_dev_masks(&dev);
    mock_dp_ctrl_override_data = 0x1404U;
    mock_aux_fec_ready_clear_fail = true;
    seed_dp_sink(&dev, 0x2000U);
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_4k240, 2331750000ULL, false, false, &plan));
    assert(mock_sink_fec_ready == 0x01U);
    assert(dev.dsc_teardown_fec_ready_mask == 0x2000U);
    assert(dev.dsc_teardown_sink_mask == 0U && dev.dsc_teardown_fec_mask == 0U);

    /* Uncompressed commit refuses to reuse link until 0x120 clear succeeds, then succeeds cleanly. */
    reset_mock();
    mock_dp_manual_enabled = dev.dp_manual_enabled;
    mock_sink_fec_ready = 0x01U;
    mock_aux_fec_ready_clear_fail = true;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_4k60, 533250000ULL, false, false, &plan));
    assert(dev.dsc_teardown_fec_ready_mask == 0x2000U);

    reset_mock();
    mock_dp_manual_enabled = dev.dp_manual_enabled;
    mock_sink_fec_ready = 0x01U;
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_4k60, 533250000ULL, false, false, &plan));
    assert(mock_sink_fec_ready == 0x00U && kms_dp_pending_dsc_mask(&dev) == 0U);
    assert(log_ev[1].cmd == NV0073_CMD_DP_AUXCH_CTRL && log_ev[1].arg0 == 0x08U && log_ev[1].arg1 == 0x120U && log_ev[1].arg3 == 0U);
    assert(log_ev[5].cmd == NV0073_CMD_DP_CONFIG_STREAM);

    /* 12. Blackwell C97D Core DSC push (head 1 -> hbase=0x2800, PPS_CTRL=0xfb). */
    reset_mock();
    reset_dev_masks(&dev);
    dev.caps.core_channel_class = 0xc97dU;
    seed_dp_sink(&dev, 0x2000U);
    assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 1U, NVDISP_SOR_PROTO_DP_A,
                                 &m_4k240, 2331750000ULL, true, false, &plan));
    assert(plan.dsc_pps_ctrl_val == 0x000000fbU);
    pb_n = 0;
    dev.core_put = 0;
    kms_hw_push_dsc_core(&dev, 0x2800U, &plan);
    assert(pb_n == 35U);
    assert(pb_log[0].method == 0x2ad4U);
    assert(pb_log[1].method == 0x2ad8U && pb_log[1].data == 0x000000fbU);
    assert(pb_log[34].method == 0x2adcU && pb_log[34].data == 0x007f1000U);

    /* 13. Volta C37D: rejects DP 1.4a DSC and emits 0 Core DSC methods. */
    reset_mock();
    reset_dev_masks(&dev);
    dev.caps.core_channel_class = 0xc37dU;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_4k240, 2331750000ULL, false, false, &plan));
    pb_n = 0;
    kms_hw_push_dsc_core(&dev, 0x2000U, &plan);
    assert(pb_n == 0U);

    /* 14. DP_SET_MANUAL_DISPLAYPORT failure aborts DSC before FLUSH(1) or DP_CTRL. */
    dev.caps.core_channel_class = 0xc77dU;
    reset_mock();
    reset_dev_masks(&dev);
    seed_dp_sink(&dev, 0x2000U);
    mock_manual_dp_st = 0x16U;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                  &m_4k240, 2331750000ULL, true, false, &plan));
    assert(!dev.dp_manual_enabled && plan.dsc_enabled == 0U && log_n == 2U);
    assert(log_ev[1].cmd == NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT);

    /* 15. Pure uncompressed sessions leave dp_manual_enabled=false and skip 0x00731365 /
     * 0x00731362; once manual mode is latched by DSC, narrow/NULL SST modes fail cleanly
     * instead of returning true without configuring DP_CONFIG_STREAM. */
    reset_mock();
    reset_dev_masks(&dev);
    assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_27gl850, 568720000ULL, false, false, &plan));
    assert(!dev.dp_manual_enabled && !mock_dp_manual_enabled && log_n == 4U);

    /* Arm manual mode (as after a DSC modeset) and verify narrow/NULL SST modes are rejected. */
    reset_mock();
    dev.dp_manual_enabled = true;
    mock_dp_manual_enabled = true;
    {
        struct nv_rs_kms_mode_timings m_narrow = {
            .pixel_clock_khz = 148500U, .hdisplay = 32U, .htotal = 64U, .vdisplay = 480U, .vtotal = 500U
        };
        assert(!kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                      &m_narrow, 148500000ULL, false, false, &plan));
        assert(log_n == 1U); /* CAPS only: aborted before FLUSH / DP_CTRL / DP_CONFIG_STREAM */
        reset_mock();
        mock_dp_manual_enabled = true;
        assert(!kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                      NULL, 148500000ULL, false, false, &plan));
        assert(log_n == 1U);
    }

    /* 16. Uncompressed DP_CONFIG_STREAM failure when manual mode is active fails link training. */
    reset_mock();
    dev.dp_manual_enabled = true;
    mock_dp_manual_enabled = true;
    mock_config_stream_fail = true;
    assert(!kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_27gl850, 568720000ULL, false, false, &plan));
    assert(dev.dp_manual_enabled && log_n == 5U);
    assert(log_ev[4].cmd == NV0073_CMD_DP_CONFIG_STREAM);

    /* 17. Uncompressed DP_CTRL fallback to insufficient 2L HBR (0x0a02) fails watermark calc (-34)
     * without issuing DP_CONFIG_STREAM! */
    reset_mock();
    dev.dp_manual_enabled = true;
    mock_dp_manual_enabled = true;
    mock_dp_ctrl_override_data = 0x0a02U;
    assert(!kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_27gl850, 568720000ULL, false, false, &plan));
    assert(log_n == 4U && log_ev[3].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE);

    /* With the rate unchanged, only the reduction from four to two lanes makes HBR2 insufficient. */
    reset_mock();
    dev.dp_manual_enabled = true;
    mock_dp_manual_enabled = true;
    mock_dp_ctrl_override_data = 0x1402U;
    assert(!kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_27gl850, 568720000ULL, false, false, &plan));
    assert(log_n == 4U && log_ev[2].cmd == NV0073_CMD_DP_CTRL && log_ev[2].arg1 == 0x1404U);
    assert(log_ev[3].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE);

    /* 18. Uncompressed DP_CTRL trained rate override (HBR2 -> HBR3) passes exact trained
     * watermarks (incl. hBlankSym at +0x18) from nv_rs_modeset_calc_dp_sst_watermark to DP_CONFIG_STREAM. */
    reset_mock();
    dev.dp_manual_enabled = true;
    mock_dp_manual_enabled = true;
    mock_dp_ctrl_override_data = 0x1e04U;
    {
        u32 exp_tu = 0U, exp_wm = 0U, exp_hb = 0U, exp_vb = 0U, logged_hb = 0U;
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x1eU, 4U, 533250000ULL,
                                                   3840U, 4000U, 8U,
                                                   &exp_tu, &exp_wm, &exp_hb, &exp_vb) == 0);
        assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_4k60, 533250000ULL, false, false, &plan));
        assert(log_n == 5U);
        assert(log_ev[4].cmd == NV0073_CMD_DP_CONFIG_STREAM);
        memcpy(&logged_hb, log_ev[4].payload + 0x18, sizeof(logged_hb));
        assert(log_ev[4].arg1 == exp_tu && log_ev[4].arg2 == exp_wm &&
               logged_hb == exp_hb && log_ev[4].arg3 == exp_vb);
    }

    /* 19. 0.6% downspread margin: 716.667 MHz 8bpc (17,201 Mbps) exceeds 4L HBR2*0.994 (17,176 Mbps)
     * and therefore enables DSC on a 4L HBR2 GPU/sink instead of marginal uncompressed HBR2. */
    reset_mock();
    reset_dev_masks(&dev);
        mock_max_link_rate = 3U; /* HBR2 */
        mock_dpcd_01[0] = 0x14U;
        seed_dp_sink(&dev, 0x2000U);
        {
        struct nv_rs_kms_mode_timings m_edge = {
            .pixel_clock_khz = 716667U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
        };
        assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_edge, 716667000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 1U && plan.link_bw == 0x14U);
    }

    /* 20. DSC FLUSH(0) failure skips sink 0x160=1 & DP_CONFIG_STREAM, and rolls back FEC & 0x120. */
    reset_mock();
    reset_dev_masks(&dev);
    seed_dp_sink(&dev, 0x2000U);
    mock_flush_exit_fail = true;
    assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 1U, 1U, NVDISP_SOR_PROTO_DP_B,
                                  &m_4k240, 2331750000ULL, true, false, &plan));
    assert(plan.dsc_enabled == 0U && !mock_gpu_fec_enabled);
    assert(mock_sink_dsc_enable == 0x00U && mock_sink_fec_ready == 0x00U);
    assert(kms_dp_pending_dsc_mask(&dev) == 0U);
    for (u32 i = 0U; i < log_n; i++) {
        assert(log_ev[i].cmd != NV0073_CMD_DP_CONFIG_STREAM);
        if (log_ev[i].cmd == NV0073_CMD_DP_AUXCH_CTRL &&
            log_ev[i].arg0 == 0x08U && log_ev[i].arg1 == 0x00160U)
            assert(log_ev[i].arg3 != 1U);
    }

    /* 20b. Margin-band mode (25,800 Mbps, between 25,764 and 25,920) on DP 2.1 UHBR link
     * tries UHBR10 x4 through all four ordered stages instead of skipping to DSC, while
     * once dp_manual_enabled is latched, UHBR is skipped so DP_CONFIG_STREAM is programmed. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dp_vers = 0x7U;
    mock_uhbr_mask = 0x1U;
    mock_dpcd_coding = 0x02U;
    mock_dpcd_uhbr_rates = 0x01U;
    seed_dp_sink(&dev, 0x2000U);
    mock_plan_calls = 0;
    {
        static const u32 exp_stages[4] = { 0x3U, 0x5U, 0x7U, 0x9U };
        struct nv_rs_kms_mode_timings m_uhbr_margin = {
            .pixel_clock_khz = 1075000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
        };
        assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_uhbr_margin, 1075000000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 0U && mock_plan_calls == 0);
        {
            u32 uhbr_n = 0U;
            for (u32 i = 0U; i < log_n; i++) {
                if (log_ev[i].cmd == NV0073_CMD_DP2X_LINK_TRAINING_CTRL) {
                    assert(uhbr_n < 4U);
                    assert(log_ev[i].arg0 == exp_stages[uhbr_n]);
                    assert(log_ev[i].arg1 == ((0x0aU << 4) | 4U)); /* UHBR10 x4 */
                    uhbr_n++;
                }
            }
            assert(uhbr_n == 4U);
        }

        /* Major C3Z5Q: When output A fails UHBR on a DP 2.1 UHBR-capable GPU, DSC MUST
         * refuse latching device-wide manual mode (0x00731365) so output B (1,269 MHz RGB8,
         * 30.456 Gbps, no DP 1.4 FEC) still trains UHBR10 x4 independently of A's history! */
        reset_mock();
        reset_dev_masks(&dev);
        mock_dp_vers = 0x7U;
        mock_uhbr_mask = 0x1U;
        mock_uhbr_fail = true;
        mock_dpcd_coding = 0x02U;
        mock_dpcd_uhbr_rates = 0x01U;
        seed_dp_sink(&dev, 0x2000U);
        mock_plan_calls = 0;
        /* Above nominal HBR3 (30.456 Gbps > 25.92 Gbps): UHBR fails, refuses latching manual mode! */
        assert(!kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                      &m_4k144, 1269000000ULL, false, false, &plan));
        assert(!dev.dp_manual_enabled && !mock_dp_manual_enabled && dev.dp_uhbr_capable);
        assert(plan.dsc_enabled == 0U && mock_plan_calls == 0);
        for (u32 i = 0U; i < log_n; i++)
            assert(log_ev[i].cmd != NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT);

        /* Margin-band mode (25.8 Gbps <= nominal 25.92 Gbps) when UHBR fails falls through to
         * RM-managed uncompressed HBR3 x4 without latching manual DP mode! */
        reset_mock();
        reset_dev_masks(&dev);
        mock_dp_vers = 0x7U;
        mock_uhbr_mask = 0x1U;
        mock_uhbr_fail = true;
        mock_dpcd_coding = 0x02U;
        mock_dpcd_uhbr_rates = 0x01U;
        seed_dp_sink(&dev, 0x2000U);
        mock_plan_calls = 0;
        assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_uhbr_margin, 1075000000ULL, false, false, &plan));
        assert(!dev.dp_manual_enabled && !mock_dp_manual_enabled && plan.dsc_enabled == 0U);
        for (u32 i = 0U; i < log_n; i++)
            assert(log_ev[i].cmd != NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT);

        /* Output B (0x0800, no DP 1.4 FEC) now trains 1,269 MHz RGB8 via UHBR10 x4 cleanly! */
        reset_mock();
        mock_dp_vers = 0x7U;
        mock_uhbr_mask = 0x1U;
        mock_fec_supported = false;
        mock_dpcd_90 = 0x00U;
        mock_dpcd_coding = 0x02U;
        mock_dpcd_uhbr_rates = 0x01U;
        seed_dp_sink(&dev, 0x0800U);
        mock_plan_calls = 0;
        assert(kms_train_dp_link_gsp(&dev, 0x0800U, 1U, 1U, NVDISP_SOR_PROTO_DP_A,
                                     &m_4k144, 1269000000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 0U && !dev.dp_manual_enabled && mock_plan_calls == 0);
        {
            u32 uhbr_n = 0U;
            for (u32 i = 0U; i < log_n; i++) {
                if (log_ev[i].cmd == NV0073_CMD_DP2X_LINK_TRAINING_CTRL)
                    uhbr_n++;
            }
            assert(uhbr_n == 4U);
        }

        /* Defense-in-depth: if manual mode were already latched, UHBR is still bypassed. */
        reset_mock();
        dev.dp_manual_enabled = true;
        mock_dp_manual_enabled = true;
        mock_dp_vers = 0x7U;
        mock_uhbr_mask = 0x1U;
        mock_plan_calls = 0;
        assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_uhbr_margin, 1075000000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 1U && mock_plan_calls > 0);
        {
            bool saw_stream = false;
            for (u32 i = 0U; i < log_n; i++) {
                assert(log_ev[i].cmd != NV0073_CMD_DP2X_LINK_TRAINING_CTRL);
                if (log_ev[i].cmd == NV0073_CMD_DP_CONFIG_STREAM)
                    saw_stream = true;
            }
            assert(saw_stream);
        }

        /* Major C5Pjk: 2-lane UHBR sink encodes 2 lanes (0x0a<<4 | 2 = 0xa2) in DP2X training
         * and rejects 30.456 Gbps (> 19.34 Gbps 2L UHBR10) while accepting 19.2 Gbps! */
        reset_mock();
        reset_dev_masks(&dev);
        mock_dp_vers = 0x7U;
        mock_uhbr_mask = 0x1U;
        mock_dpcd_01[0] = 0x1eU;
        mock_dpcd_01[1] = 0x82U; /* 2 lanes */
        mock_dpcd_coding = 0x02U;
        mock_dpcd_uhbr_rates = 0x01U;
        seed_dp_sink(&dev, 0x0800U);
        assert(!kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                      &m_4k144, 1269000000ULL, false, false, &plan));
        {
            struct nv_rs_kms_mode_timings m_2l_uhbr10 = {
                .pixel_clock_khz = 800000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
            };
            reset_mock();
            reset_dev_masks(&dev);
            mock_dp_vers = 0x7U;
            mock_uhbr_mask = 0x1U;
            mock_dpcd_01[0] = 0x1eU;
            mock_dpcd_01[1] = 0x82U; /* 2 lanes */
            mock_dpcd_coding = 0x02U;
            mock_dpcd_uhbr_rates = 0x01U;
            seed_dp_sink(&dev, 0x0800U);
            assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                         &m_2l_uhbr10, 800000000ULL, false, false, &plan));
            u32 uhbr_2l = 0U;
            for (u32 i = 0U; i < log_n; i++) {
                if (log_ev[i].cmd == NV0073_CMD_DP2X_LINK_TRAINING_CTRL) {
                    u32 dp2x_data = 0U;
                    memcpy(&dp2x_data, log_ev[i].payload + 0x0c, 4);
                    assert(dp2x_data == 0xa2U);
                    uhbr_2l++;
                }
            }
            assert(uhbr_2l == 4U);
        }
    }

    /* 20c. In manual mode, when RBR fits raw bitrate but fails HBlank watermark precheck
     * (1920/1928 @ 148.5 MHz needs 11 HBlank px at RBR, 8 at HBR), step up to HBR (0x0a04). */
    reset_mock();
    reset_dev_masks(&dev);
    dev.dp_manual_enabled = true;
    mock_dp_manual_enabled = true;
    {
        struct nv_rs_kms_mode_timings m_tight_hb = {
            .pixel_clock_khz = 148500U, .hdisplay = 1920U, .htotal = 1928U, .vdisplay = 1080U, .vtotal = 1125U
        };
        u32 exp_tu = 0U, exp_wm = 0U, exp_hb = 0U, exp_vb = 0U;
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x06U, 4U, 148500000ULL,
                                                   1920U, 1928U, 8U,
                                                   &exp_tu, &exp_wm, &exp_hb, &exp_vb) == -34);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x0aU, 4U, 148500000ULL,
                                                   1920U, 1928U, 8U,
                                                   &exp_tu, &exp_wm, &exp_hb, &exp_vb) == 0);
        assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_tight_hb, 148500000ULL, false, false, &plan));
        assert(log_n == 5U);
        assert(log_ev[2].cmd == NV0073_CMD_DP_CTRL && (log_ev[2].arg1 & 0xff1fU) == 0x0a04U);
        assert(log_ev[4].cmd == NV0073_CMD_DP_CONFIG_STREAM &&
               log_ev[4].arg1 == exp_tu && log_ev[4].arg2 == exp_wm);
    }

    /* 20d. Bit-exact bps comparison (0.6% margin): 214.700 MHz RGB8 (5,152,800,000 bps)
     * fits 4L RBR*0.994 (5,152,896,000 bps) uncompressed even without DSC, while 214.705 MHz
     * (5,152,920,000 bps) exceeds 4L RBR capacity and is rejected when DSC is unsupported. */
    reset_mock();
    reset_dev_masks(&dev);
        mock_dsc_supported = false;
        mock_max_link_rate = 1U; /* RBR */
        mock_dpcd_01[0] = 0x06U;
        mock_dpcd_01[1] = 0x84U;
        seed_dp_sink(&dev, 0x0800U);
    {
        struct nv_rs_kms_mode_timings m_rbr_fit = {
            .pixel_clock_khz = 214700U, .hdisplay = 1920U, .htotal = 2200U, .vdisplay = 1080U, .vtotal = 1125U
        };
        struct nv_rs_kms_mode_timings m_rbr_over = {
            .pixel_clock_khz = 214705U, .hdisplay = 1920U, .htotal = 2200U, .vdisplay = 1080U, .vtotal = 1125U
        };
        assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_rbr_fit, 214700000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 0U && log_ev[2].cmd == NV0073_CMD_DP_CTRL &&
               (log_ev[2].arg1 & 0xff1fU) == 0x0604U);

        /* In auto mode (!dp_manual_enabled), 214.705 MHz (<= nominal 5.184 Gbps) falls through
         * to RM-managed uncompressed RBR x4 when DSC is unsupported, while 216.001 MHz (> nominal)
         * and manual-mode 214.705 MHz are rejected cleanly! */
        reset_mock();
        mock_dsc_supported = false;
        mock_max_link_rate = 1U;
        mock_dpcd_01[0] = 0x06U;
        mock_dpcd_01[1] = 0x84U;
        assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_rbr_over, 214705000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 0U && !dev.dp_manual_enabled);

        reset_mock();
        mock_dsc_supported = false;
        mock_max_link_rate = 1U;
        mock_dpcd_01[0] = 0x06U;
        mock_dpcd_01[1] = 0x84U;
        {
            struct nv_rs_kms_mode_timings m_rbr_above_nom = {
                .pixel_clock_khz = 216001U, .hdisplay = 1920U, .htotal = 2200U, .vdisplay = 1080U, .vtotal = 1125U
            };
            assert(!kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                          &m_rbr_above_nom, 216001000ULL, false, false, &plan));
        }

        reset_mock();
        dev.dp_manual_enabled = true;
        mock_dp_manual_enabled = true;
        mock_dsc_supported = false;
        mock_max_link_rate = 1U;
        mock_dpcd_01[0] = 0x06U;
        mock_dpcd_01[1] = 0x84U;
        assert(!kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                      &m_rbr_over, 214705000ULL, false, false, &plan));

        /* Exact RBR*0.994 boundary (214.704 MHz = 5,152,896,000 bps): matches dp_dsc.rs
         * strict `<` limit (214.703 MHz fits RBR in manual mode, whereas 214.704 MHz steps
         * up to HBR on HBR-capable links and uses DSC on RBR-max DSC links). */
        struct nv_rs_kms_mode_timings m_rbr_exact_below = {
            .pixel_clock_khz = 214703U, .hdisplay = 1920U, .htotal = 2400U, .vdisplay = 1080U, .vtotal = 1125U
        };
        struct nv_rs_kms_mode_timings m_rbr_exact_eq = {
            .pixel_clock_khz = 214704U, .hdisplay = 1920U, .htotal = 2400U, .vdisplay = 1080U, .vtotal = 1125U
        };
        reset_mock();
        reset_dev_masks(&dev);
        dev.dp_manual_enabled = true;
        mock_dp_manual_enabled = true;
        mock_max_link_rate = 2U; /* HBR */
        mock_dpcd_01[0] = 0x0aU;
        mock_dpcd_01[1] = 0x84U;
        assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_rbr_exact_below, 214703000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 0U && log_ev[2].cmd == NV0073_CMD_DP_CTRL &&
               (log_ev[2].arg1 & 0xff1fU) == 0x0604U);

        reset_mock();
        dev.dp_manual_enabled = true;
        mock_dp_manual_enabled = true;
        mock_max_link_rate = 2U; /* HBR */
        mock_dpcd_01[0] = 0x0aU;
        mock_dpcd_01[1] = 0x84U;
        assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_rbr_exact_eq, 214704000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 0U && log_ev[2].cmd == NV0073_CMD_DP_CTRL &&
               (log_ev[2].arg1 & 0xff1fU) == 0x0a04U);

        reset_mock();
        reset_dev_masks(&dev);
        mock_dsc_supported = true;
        mock_max_link_rate = 1U; /* RBR max (auto mode) */
        mock_dpcd_01[0] = 0x06U;
        mock_dpcd_01[1] = 0x84U;
        seed_dp_sink(&dev, 0x2000U);
        assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_rbr_exact_eq, 214704000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 1U && plan.link_bw == 0x06U);

        /* Matching RBR-only exact-capacity case with manual mode already latched:
         * must still route to DSC and submit DP_CONFIG_STREAM instead of failing in SST loop. */
        reset_mock();
        reset_dev_masks(&dev);
        dev.dp_manual_enabled = true;
        mock_dp_manual_enabled = true;
        mock_dsc_supported = true;
        mock_max_link_rate = 1U; /* RBR max (manual mode) */
        mock_dpcd_01[0] = 0x06U;
        mock_dpcd_01[1] = 0x84U;
        seed_dp_sink(&dev, 0x2000U);
        assert(kms_train_dp_link_gsp(&dev, 0x2000U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_rbr_exact_eq, 214704000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 1U && plan.link_bw == 0x06U);
        {
            bool saw_stream = false;
            for (u32 i = 0U; i < log_n; i++) {
                if (log_ev[i].cmd == NV0073_CMD_DP_CONFIG_STREAM)
                    saw_stream = true;
            }
            assert(saw_stream);
        }
    }

    /* 20f. Legacy RM-managed uncompressed fallback when AUX DPCD 0x0000e is unreadable and
     * dp_manual_enabled=false: 1,078,000 kHz RGB8 (25,872 Mbps <= nominal 25,920 Mbps) still
     * issues DP_CTRL HBR3 x4 instead of being diverted into DSC with unverified sink caps. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_max_link_rate = 4U; /* HBR3 */
    mock_uhbr_mask = 0U;
    mock_aux_0e_fail = true;
    {
        struct nv_rs_kms_mode_timings m_hbr3_legacy = {
            .pixel_clock_khz = 1078000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
        };
        seed_dp_sink(&dev, 0x0800U);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_FAKE);
        assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m_hbr3_legacy, 1078000000ULL, false, false, &plan));
        assert(plan.dsc_enabled == 0U && log_ev[2].cmd == NV0073_CMD_DP_CTRL &&
               (log_ev[2].arg1 & 0xff1fU) == 0x1e04U);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_FAKE);
        assert(dev.dp_sink[11].bw == KMS_DP_FAKE_LINK_BW &&
               dev.dp_sink[11].lanes == KMS_DP_FAKE_LANES);
    }

    /* 20e. In manual DP mode, SET_SOR_FLUSH_MODE(true) failure MUST abort before DP_CTRL
     * or SET_SOR_FLUSH_MODE(false). */
    reset_mock();
    reset_dev_masks(&dev);
    dev.dp_manual_enabled = true;
    mock_dp_manual_enabled = true;
    mock_flush_enter_fail = true;
    assert(!kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                  &m_27gl850, 568720000ULL, false, false, &plan));
    assert(log_n == 2U && log_ev[1].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && log_ev[1].arg0 == 1U);
    for (u32 i = 0U; i < log_n; i++)
        assert(log_ev[i].cmd != NV0073_CMD_DP_CTRL);

    /* 22. GET_CAPS byte 0x1d == 0 sets DISABLE_DOWNSPREAD and USE_DOWNSPREAD_FORCE. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_downspread = 0U;
    assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_27gl850, 568720000ULL, false, false, &plan));
    assert(log_ev[2].cmd == NV0073_CMD_DP_CTRL && log_ev[2].arg0 == 0x187U &&
           log_ev[2].arg1 == 0x1404U);

    /* 23. TRAIN_PHY_REPEATER when the GPU flag is set and both counts are 0. */
    reset_mock();
    reset_dev_masks(&dev);
    seed_dp_sink(&dev, 0x0800U);
    assert(dev.dp_sink[11].phy_dpcd_ok && dev.dp_sink[11].phy_rm_ok &&
           dev.dp_sink[11].phy_dpcd == 0U && dev.dp_sink[11].phy_rm == 0U);
    mock_phy_repeater = 1U;
    assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_27gl850, 568720000ULL, false, false, &plan));
    assert(log_ev[2].cmd == NV0073_CMD_DP_CTRL && log_ev[2].arg0 == 0x2083U &&
           (log_ev[2].arg1 & 0x00780000U) == 0U && log_ev[2].arg1 == 0x1404U);

    /* 23b. One repeater: a successful FALLBACK_CONFIG at target 1 continues to target 0. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_phy_repeater = 1U;
    mock_lttpr_byte = 0x80U;
    mock_dfp_phy = 1U;
    seed_dp_sink(&dev, 0x0800U);
    assert(dev.dp_sink[11].phy_dpcd == 1U && dev.dp_sink[11].phy_rm == 1U);
    mock_dp_ctrl_fail_n = 1U;
    mock_dp_ctrl_retry_ms = 0U;
    assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_27gl850, 568720000ULL, false, false, &plan));
    {
        u32 ctrl_n = 0U;
        bool saw_fb_t1 = false, saw_t0 = false;
        for (u32 i = 0U; i < log_n; i++) {
            if (log_ev[i].cmd != NV0073_CMD_DP_CTRL)
                continue;
            ctrl_n++;
            if ((log_ev[i].arg0 & NV0073_DP_CMD_FALLBACK_CONFIG) != 0U &&
                (log_ev[i].arg1 & 0x00780000U) == 0x00080000U)
                saw_fb_t1 = true;
            if ((log_ev[i].arg0 & NV0073_DP_CMD_FALLBACK_CONFIG) == 0U &&
                (log_ev[i].arg1 & 0x00780000U) == 0U)
                saw_t0 = true;
        }
        assert(ctrl_n == 3U && saw_fb_t1 && saw_t0);
    }

    /* 24. retryTimeMs: two refused DP_CTRL calls, two sleeps, then success. No fallback. */
    reset_mock();
    reset_dev_masks(&dev);
    mock_dp_ctrl_fail_n = 2U;
    mock_dp_ctrl_retry_ms = 5U;
    assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_27gl850, 568720000ULL, false, false, &plan));
    {
        u32 ctrl_n = 0U, conn_n = 0U;
        for (u32 i = 0U; i < log_n; i++) {
            if (log_ev[i].cmd == NV0073_CMD_DP_CTRL)
                ctrl_n++;
            if (log_ev[i].cmd == NV0073_CMD_SYSTEM_GET_CONNECT_STATE)
                conn_n++;
            assert((log_ev[i].arg0 & NV0073_DP_CMD_FALLBACK_CONFIG) == 0U ||
                   log_ev[i].cmd != NV0073_CMD_DP_CTRL);
        }
        assert(ctrl_n == 3U && conn_n == 2U);
        assert(sleep_calls == 2U && last_sleep_ms == 5U);
    }

    /* 25. NOTIFY_LT stays off unless the param and the GMC ABI are both set. */
    reset_mock();
    reset_dev_masks(&dev);
    dp_notify_lt = true;
    assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_27gl850, 568720000ULL, false, false, &plan));
    for (u32 i = 0U; i < log_n; i++)
        assert(log_ev[i].cmd != NV0073_CMD_DP_NOTIFY_LT);
    reset_mock();
    reset_dev_masks(&dev);
    dp_notify_lt = true;
    dev.caps.rm_abi_flags |= NV_RS_KMS_ABI_FLAG_GMC;
    assert(kms_train_dp_link_gsp(&dev, 0x0800U, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                 &m_27gl850, 568720000ULL, false, false, &plan));
    {
        u32 note_n = 0U;
        bool saw_ctrl = false;
        for (u32 i = 0U; i < log_n; i++) {
            if (log_ev[i].cmd == NV0073_CMD_DP_CTRL)
                saw_ctrl = true;
            if (log_ev[i].cmd == NV0073_CMD_DP_NOTIFY_LT) {
                assert(log_ev[i].size == 12U);
                assert(log_ev[i].payload[8] == (saw_ctrl ? 0U : 1U));
                note_n++;
            }
        }
        assert(note_n == 2U && saw_ctrl);
    }

    /* 26. SET_MANUAL_DISPLAYPORT helper is idempotent. The probe gate is dp_manual_at_init. */
    reset_mock();
    reset_dev_masks(&dev);
    assert(!dp_manual_at_init);
    assert(!dev.dp_manual_enabled);
    assert(kms_enable_dp_manual_mode_gsp(&dev));
    assert(dev.dp_manual_enabled && mock_dp_manual_enabled);
    assert(log_n == 1U && log_ev[0].cmd == NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT);
    assert(kms_enable_dp_manual_mode_gsp(&dev));
    assert(log_n == 1U);

    /* 21. Direct Rust FFI edge-case coverage for nv_rs_modeset_calc_dp_sst_watermark(). */
    {
        u32 tu = 0U, wm = 0U, hb = 0U, vb = 0U;
        u8 caps60[60], caps64[64];
        memset(caps60, 0, sizeof(caps60));
        memset(caps64, 0, sizeof(caps64));

        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 4U, 148500000ULL, 1920U, 2200U, 8U,
                                                   NULL, &wm, &hb, &vb) == -22);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 4U, 148500000ULL, 1920U, 2200U, 8U,
                                                   &tu, NULL, &hb, &vb) == -22);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 4U, 148500000ULL, 1920U, 2200U, 8U,
                                                   &tu, &wm, NULL, &vb) == -22);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 4U, 148500000ULL, 1920U, 2200U, 8U,
                                                   &tu, &wm, &hb, NULL) == -22);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 4U, 148500000ULL, 1920U, 2200U, 7U,
                                                   &tu, &wm, &hb, &vb) == -22);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x05U, 4U, 148500000ULL, 1920U, 2200U, 8U,
                                                   &tu, &wm, &hb, &vb) == -22);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 3U, 148500000ULL, 1920U, 2200U, 8U,
                                                   &tu, &wm, &hb, &vb) == -22);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 4U, 0ULL, 1920U, 2200U, 8U,
                                                   &tu, &wm, &hb, &vb) == -22);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 4U, 148500000ULL, 60U, 2200U, 8U,
                                                   &tu, &wm, &hb, &vb) == -22);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 4U, 148500000ULL, 1920U, 1920U, 8U,
                                                   &tu, &wm, &hb, &vb) == -22);

        /* 60B and 64B DP_GET_CAPS: caps[0x16] toggles increased watermark floor (20 -> 22). */
        assert(nv_rs_modeset_calc_dp_sst_watermark(caps60, sizeof(caps60), 0x1eU, 4U, 148500000ULL,
                                                   1920U, 2200U, 8U, &tu, &wm, &hb, &vb) == 0);
        assert(tu == 64U && wm == 20U);
        caps60[0x16] = 1U;
        assert(nv_rs_modeset_calc_dp_sst_watermark(caps60, sizeof(caps60), 0x1eU, 4U, 148500000ULL,
                                                   1920U, 2200U, 8U, &tu, &wm, &hb, &vb) == 0);
        assert(tu == 64U && wm == 22U);
        caps64[0x16] = 1U;
        assert(nv_rs_modeset_calc_dp_sst_watermark(caps64, sizeof(caps64), 0x1eU, 4U, 148500000ULL,
                                                   1920U, 2200U, 8U, &tu, &wm, &hb, &vb) == 0);
        assert(tu == 64U && wm == 22U);
        /* Short caps (< 60B) safely ignore caps[0x16] and fall back to floor 20. */
        assert(nv_rs_modeset_calc_dp_sst_watermark(caps60, 16U, 0x1eU, 4U, 148500000ULL,
                                                   1920U, 2200U, 8U, &tu, &wm, &hb, &vb) == 0);
        assert(tu == 64U && wm == 20U);

        /* 6, 10, 12 bpc valid calls and -34 (-ERANGE) bandwidth failure. */
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x06U, 4U, 148500000ULL, 1920U, 2200U, 6U,
                                                   &tu, &wm, &hb, &vb) == 0 && tu == 64U);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x14U, 4U, 148500000ULL, 1920U, 2200U, 10U,
                                                   &tu, &wm, &hb, &vb) == 0 && tu == 64U);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x1eU, 4U, 148500000ULL, 1920U, 2200U, 12U,
                                                   &tu, &wm, &hb, &vb) == 0 && tu == 64U);
        assert(nv_rs_modeset_calc_dp_sst_watermark(NULL, 0U, 0x1eU, 4U, 1188000000ULL, 3840U, 4000U, 8U,
                                                   &tu, &wm, &hb, &vb) == -34);
    }

    return 0;
}
"""

DRM_CLOCK_TEST_HEADER = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

struct drm_device { int event_lock; };
struct drm_format_info { u32 format; };
struct drm_framebuffer {
    const struct drm_format_info *format;
    u32 width, height, pitches[1], offsets[1];
    u64 modifier;
    struct { u32 id; } base;
};
struct drm_plane_state {
    struct drm_framebuffer *fb;
    u32 src_x, src_y, src_w, src_h, crtc_x, crtc_y, crtc_w, crtc_h;
    bool visible;
};
struct drm_plane { struct drm_plane_state *state; };
struct nv_rs_drm_crtc {
    u32 head, hw_cursor_fb_id;
    int cursor_lock;
    struct { struct drm_framebuffer *primary; bool off_pending; } timed_out;
};
struct drm_crtc {
    struct drm_device *dev;
    struct drm_plane *primary, *cursor;
    struct nv_rs_drm_crtc nv;
};
#define to_nv_crtc(c) (&(c)->nv)
struct drm_pending_vblank_event { struct { int *fence; } base; };
struct work_struct { bool queued; };
#define READ_ONCE(v) (v)
#define WRITE_ONCE(v, x) ((v) = (x))
struct drm_connector_state { struct drm_crtc *crtc; };
struct drm_connector { struct drm_device *dev; struct drm_connector_state *state; };
struct drm_display_mode {
    int hdisplay, hsync_start, hsync_end, htotal;
    int vdisplay, vsync_start, vsync_end, vtotal;
    int clock;
    u32 flags;
};
enum drm_mode_status { MODE_OK = 0, MODE_CLOCK_HIGH = 1, MODE_CLOCK_LOW = 2 };
#define NV_RS_HAVE_DRM_CONN_MODE_VALID_CONST 1
#define drm_connector_mask(c) 1U
#define NV_RS_KMS_CONN_HDMI 2U
#define BIT(n) (1U << (n))
struct drm_crtc_state {
    bool enable;
    bool active;
    bool async_flip;
    bool needs_modeset, mode_changed;
    struct drm_pending_vblank_event *event;
    u32 connector_mask;
    struct drm_display_mode adjusted_mode;
};
typedef struct {
    struct drm_crtc_state *prev, *next;
    bool allow_modeset;
} nv_rs_drm_atomic_state_t;
struct nv_rs_hdmi_output { u32 bpc, frl_rate, source_10bpc; };
static struct nv_rs_hdmi_output mock_output;

struct nv_rs_kms_device { int dummy; };
struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz;
    u32 hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal;
    u32 flags;
};
struct nv_rs_kms_gpu_caps {
    u8  display_present;
    u32 core_channel_class;
};
struct nv_rs_kms_connector_info {
    u32 dpy_id, type, sor_index;
    u8 connected;
};
"""

DRM_CLOCK_TEST_OPS = r"""
struct nv_rs_drm_device {
    struct nv_rs_kms_gpu_caps caps;
    void *pdev;
    struct nv_rs_kms_device *kms_dev;
    u32 num_connectors;
    struct nv_rs_drm_connector connectors[2];
};
#define __ffs(n) __builtin_ctz(n)
#define is_power_of_2(n) ((n) && !((n) & ((n) - 1U)))
static u64 mock_hdmi_route(struct nv_rs_kms_device *dev, u32 dpy_id) {
    (void)dev;
    return (1ULL << 40) | dpy_id;
}
struct nv_rs_kms_ops {
    u64 (*hdmi_route)(struct nv_rs_kms_device *, u32);
    int (*validate_mode)(struct nv_rs_kms_device *dev, u32 dpy_id,
                         u32 connector_type, u32 sor_index,
                         const struct nv_rs_kms_mode_timings *mode,
                         u32 fb_format, bool confirmed_only, struct nv_rs_hdmi_output *hdmi);
};

static struct nv_rs_kms_ops nv_kms;
static struct nv_rs_drm_device mock_nv_dev;
static struct drm_plane_state *mock_new_ps;
static u32 mock_validate_calls;
static u32 mock_validate_last_dpy;
static u32 mock_validate_last_fmt;
static u32 mock_validate_last_clk;
static bool mock_confirmed_only, mock_pending_deep_color;
static int mock_validate_rc;

static int mock_validate_mode(struct nv_rs_kms_device *dev, u32 dpy_id,
                              u32 connector_type, u32 sor_index,
                              const struct nv_rs_kms_mode_timings *mode,
                              u32 fb_format, bool confirmed_only, struct nv_rs_hdmi_output *hdmi) {
    if (hdmi) {
        *hdmi = mock_output;
        if (mock_pending_deep_color && !confirmed_only)
            hdmi->bpc = 10;
    }
    (void)dev; (void)connector_type; (void)sor_index;
    mock_validate_calls++;
    mock_confirmed_only = confirmed_only;
    mock_validate_last_dpy = dpy_id;
    mock_validate_last_fmt = fb_format;
    mock_validate_last_clk = mode ? mode->pixel_clock_khz : 0U;
    return mock_validate_rc;
}

static struct nv_rs_drm_device *to_nv_drm_dev(struct drm_device *dev) {
    (void)dev;
    return &mock_nv_dev;
}
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *nv_dev, int *idx) {
    *idx = 0;
    return nv_dev->kms_dev;
}
static void nv_rs_kms_exit(int idx) { (void)idx; }
static struct nv_rs_drm_connector *to_nv_conn(struct drm_connector *c) {
    return (struct nv_rs_drm_connector *)((char *)c - offsetof(struct nv_rs_drm_connector, base));
}
static struct drm_crtc_state *drm_atomic_get_new_crtc_state(nv_rs_drm_atomic_state_t *s,
                                                            struct drm_crtc *c) {
    (void)c;
    return s->next;
}
static struct drm_crtc_state *drm_atomic_get_old_crtc_state(nv_rs_drm_atomic_state_t *s,
                                                            struct drm_crtc *c) {
    (void)c;
    return s->prev;
}
static struct drm_connector_state *drm_atomic_get_new_connector_state(nv_rs_drm_atomic_state_t *s,
                                                                      struct drm_connector *c) {
    (void)s;
    return c->state;
}
static struct drm_plane_state *drm_atomic_get_new_plane_state(nv_rs_drm_atomic_state_t *s,
                                                              struct drm_plane *p) {
    (void)s; (void)p;
    return mock_new_ps;
}
static bool nv_rs_async_flip_fb_programmable(struct nv_rs_drm_device *nv_dev,
                                             struct drm_plane_state *ps) {
    (void)nv_dev; (void)ps;
    return true;
}
static bool drm_atomic_crtc_needs_modeset(const struct drm_crtc_state *s) {
    return s->needs_modeset || s->mode_changed;
}
"""

DRM_COMPLETION_MOCK = r"""
enum { DRM_LINK_STATUS_GOOD, DRM_LINK_STATUS_BAD };
static int sent, armed, hotplug, status, last_fence;
static bool unplugged;
#define drm_dev_enter(dev, idx) (*(idx) = 7, !unplugged)
#define drm_dev_exit(idx) assert((idx) == 7)
#define schedule_work(w) ((w)->queued = true)
#define drm_connector_set_link_status_property(c, value) (status = (value))
#define drm_sysfs_hotplug_event(dev) do { assert(!(dev)->event_lock); hotplug++; } while (0)
#define drm_crtc_vblank_get(c) (0)
#define drm_crtc_arm_vblank_event(c, e) (armed++)
#define dma_fence_set_error(f, err) do { assert((err) < 0 && !*(f)); *(f) = (err); } while (0)
static void drm_crtc_send_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *event) {
    assert(c->dev->event_lock);
    last_fence = event->base.fence ? *event->base.fence : 0;
    sent++;
}
"""

DRM_FLUSH_MOCK = r"""
struct nv_rs_kms_memory { bool is_vidmem; };
struct mock_sg { u32 nents; void *sgl; };
struct mock_gem {
    int kind;
    struct mock_sg *import_sgt, *fbdev_sgt;
    struct nv_rs_kms_memory *kms_mem;
};
struct nv_rs_drm_fb {
    struct drm_framebuffer base;
    bool has_modifier;
    struct mock_gem *nv_gem;
};
static struct nv_rs_kms_head_commit submitted;
static unsigned submit_calls;
#define to_nv_fb(fb) container_of(fb, struct nv_rs_drm_fb, base)
#define NV_RS_GEM_DMABUF 1
#define sg_dma_address(sg) 0ULL
#define dma_sync_sgtable_for_device(...) assert(0)
#define nv_rs_fill_commit_audio_eld_from_raw(...) ((void)0)
#define nv_rs_trace_kms_flip(...) ((void)0)
#define pr_warn_ratelimited(...) assert(0)
#define mutex_lock spin_lock
#define mutex_unlock spin_unlock
static int nv_rs_crtc_submit(struct nv_rs_drm_crtc *crtc, nv_rs_drm_atomic_state_t *state,
                             struct nv_rs_kms_device *kms, const struct nv_rs_kms_head_commit *commit,
                             struct drm_framebuffer *primary, struct drm_framebuffer *cursor,
                             const struct nv_rs_drm_connector *conn) {
    assert(crtc->cursor_lock && kms && state && conn);
    assert(!!primary == !!commit->primary_dma_valid);
    assert(!!cursor == !!commit->cursor_mem);
    submitted = *commit;
    submit_calls++;
    return 0;
}
"""

DRM_CLOCK_TEST_MAIN = r"""
int main(void) {
    struct drm_device ddev = {0};
    struct drm_crtc crtc = { .dev = &ddev };
    struct nv_rs_drm_crtc_state prev = {0}, next = {0};
    struct nv_rs_drm_commit request = { .base = { &prev.base, &next.base, true } };
#define st next.base
    st = (struct drm_crtc_state){
        .connector_mask = 1U,
        .enable = true,
        .active = true,
        .adjusted_mode = { .hdisplay = 3840, .vdisplay = 2160, .clock = 2331750 },
    };

    /* Ada (C77D < C97D): 2,331,750 kHz exceeds 31-bit single-head limit -> -EINVAL. */
    mock_nv_dev.caps.display_present = 1;
    mock_nv_dev.caps.core_channel_class = 0xc77dU;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);

    /* Exact 31-bit boundary: 2,147,483 kHz passes, 2,147,484 kHz fails. */
    st.adjusted_mode.clock = 2147483;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == 0);
    st.adjusted_mode.clock = 2147484;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);

    /* 4K@144Hz (1,269,000 kHz) passes on Ada C77D. */
    st.adjusted_mode.clock = 1269000;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == 0);

    /* Blackwell C97D & CA7D program high clock bits -> 2,331,750 kHz passes. */
    st.adjusted_mode.clock = 2331750;
    mock_nv_dev.caps.core_channel_class = 0xc97dU;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == 0);
    mock_nv_dev.caps.core_channel_class = 0xca7dU;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == 0);

    /* Headless (display_present == 0) does not reject high clock. */
    mock_nv_dev.caps.display_present = 0;
    mock_nv_dev.caps.core_channel_class = 0xc77dU;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == 0);

    /* Negative or zero clock rejected cleanly. */
    mock_nv_dev.caps.display_present = 1;
    st.adjusted_mode.clock = 0;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);
    st.adjusted_mode.clock = -1;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);

    /* Connector mode_valid mirrors pre-C97D 31-bit filter so 4K@240Hz is pruned
     * before atomic modeset, letting userspace auto-select 4K@120Hz DSC. */
    struct nv_rs_drm_connector nv_conn;
    memset(&nv_conn, 0, sizeof(nv_conn));
    nv_conn.base.dev = &ddev;
    nv_conn.info.dpy_id = 0x2000U;
    nv_conn.info.type = 3U;
    nv_conn.info.sor_index = 1U;
    struct drm_display_mode m = { .hdisplay = 3840, .htotal = 4000, .vdisplay = 2160, .vtotal = 2222, .clock = 2331750 };
    mock_nv_dev.caps.display_present = 1;
    mock_nv_dev.caps.core_channel_class = 0xc77dU;
    assert(nv_rs_conn_mode_valid(&nv_conn.base, &m) == MODE_CLOCK_HIGH);
    m.clock = 2147484;
    assert(nv_rs_conn_mode_valid(&nv_conn.base, &m) == MODE_CLOCK_HIGH);
    m.clock = 2147483;
    assert(nv_rs_conn_mode_valid(&nv_conn.base, &m) == MODE_OK);
    m.clock = 1188000; /* 4K@120Hz DSC */
    assert(nv_rs_conn_mode_valid(&nv_conn.base, &m) == MODE_OK);
    m.clock = 2331750;
    mock_nv_dev.caps.core_channel_class = 0xc97dU;
    assert(nv_rs_conn_mode_valid(&nv_conn.base, &m) == MODE_OK);
    mock_nv_dev.caps.display_present = 0;
    mock_nv_dev.caps.core_channel_class = 0xc77dU;
    assert(nv_rs_conn_mode_valid(&nv_conn.base, &m) == MODE_OK);
    mock_nv_dev.caps.display_present = 1;
    assert(nv_rs_conn_mode_valid(&nv_conn.base, NULL) == MODE_CLOCK_LOW);
    m.clock = 0;
    assert(nv_rs_conn_mode_valid(&nv_conn.base, &m) == MODE_CLOCK_LOW);

    /* Major C4IM5: Both mode_valid and atomic_check delegate link/DSC feasibility to
     * nv_kms.validate_mode, while steady-state page flips skip RM/AUX round-trips! */
    struct nv_rs_kms_device dummy_kms = {0};
    struct drm_connector_state cs = { .crtc = &crtc };
    struct drm_format_info fmt8 = { .format = 0x34325258U };
    struct drm_format_info fmt10 = { .format = 0x30334258U }; /* XB30 */
    struct drm_framebuffer fb8 = { .format = &fmt8 };
    struct drm_framebuffer fb10 = { .format = &fmt10 };
    struct drm_plane_state ps8 = { .fb = &fb8 };
    struct drm_plane_state ps10 = { .fb = &fb10 };
    struct drm_plane prim = { .state = &ps8 };
    crtc.primary = &prim;
    mock_nv_dev.kms_dev = &dummy_kms;
    mock_nv_dev.num_connectors = 1U;
    mock_nv_dev.connectors[0] = nv_conn;
    mock_nv_dev.connectors[0].base.state = &cs;
    nv_kms.hdmi_route = mock_hdmi_route;
    nv_kms.validate_mode = mock_validate_mode;

    /* mode_valid rejects unavailable DSC with MODE_CLOCK_HIGH */
    mock_validate_calls = 0U;
    mock_validate_rc = -EINVAL;
    m.clock = 1188000;
    assert(nv_rs_conn_mode_valid(&nv_conn.base, &m) == MODE_CLOCK_HIGH);
    assert(mock_validate_calls == 1U && mock_validate_last_dpy == 0x2000U && mock_validate_last_clk == 1188000U);

    /* atomic_check rejects on modeset with -EINVAL */
    mock_validate_calls = 0U;
    mock_new_ps = &ps8;
    st.needs_modeset = true;
    st.adjusted_mode = m;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);
    assert(mock_validate_calls == 1U && mock_validate_last_dpy == 0x2000U && mock_validate_last_fmt == 0x34325258U);

    /* Steady-state page flip (needs_modeset=false, same format) skips validate_mode */
    mock_validate_calls = 0U;
    st.needs_modeset = false;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == 0);
    assert(mock_validate_calls == 0U);

    /* Reject an unconfirmed clear even when the primary is inherited.
     * Dropping the primary must still be able to finish the clear. */
    crtc.nv.timed_out.off_pending = true;
    mock_new_ps = NULL;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EBUSY);
    struct drm_plane_state clear = {0};
    mock_new_ps = &clear;
    assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
    crtc.nv.timed_out.off_pending = false;
    mock_new_ps = &ps8;

    /* An EDID change can invalidate even a same-format HDMI page flip.
     * Reject before the atomic helper swaps state. */
    mock_nv_dev.connectors[0].info.type = 2U;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);
    assert(mock_validate_calls == 1U && mock_validate_last_fmt == 0x34325258U);
    /* A timing that still fits but needs different wire settings cannot
     * trigger a hidden modeset in a tearing flip or a late recheck. */
    mock_validate_rc = 0;
    /* A rejected SET allowed the previous 10 bpc surface at RGB8. The
     * compositor's next page flip must keep that link, even when the
     * monitor advertises 10 bpc and RM might accept a retry. */
    mock_new_ps = &ps10;
    prev.hdmi = mock_output = (struct nv_rs_hdmi_output){ .bpc = 8, .source_10bpc = 1 };
    mock_pending_deep_color = true;
    request.base.allow_modeset = false;
    assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
    assert(next.hdmi.bpc == 8 && !st.mode_changed && !request.hdmi_modeset);
    assert(!request.hdmi_retry && mock_confirmed_only);

    /* A primary clear leaves HDMI active. Follow XB30 from validation
     * through the worker, both at 10 bpc over FRL and with RGB8 fallback. */
    struct drm_plane_state empty = {0};
    struct nv_rs_kms_memory image = {0};
    struct mock_gem gem = { .kms_mem = &image };
    struct drm_format_info argb = { .format = 0x34325241U };
    struct nv_rs_drm_fb cursor_fb = { .base = { .format = &argb, .base.id = 42 }, .nv_gem = &gem };
    struct drm_plane_state move = { .fb = &cursor_fb.base, .visible = true, .crtc_w = 64, .crtc_h = 64 };
    struct drm_plane cursor = { .state = &move };
    for (int deep = 1; deep >= 0; --deep) {
        prim.state = mock_new_ps = &ps10;
        st.adjusted_mode.hdisplay = deep ? 2560 : 3840;
        st.adjusted_mode.vdisplay = deep ? 1440 : 2160;
        st.adjusted_mode.clock = deep ? 497750 : 297000;
        prev = next;
        prev.hdmi = mock_output = (struct nv_rs_hdmi_output){
            .bpc = deep ? 10 : 8, .frl_rate = deep ? 2 : 0, .source_10bpc = 1,
        };
        assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
        assert(next.hdmi_fb_format == fmt10.format && !st.mode_changed);
        for (int cursor_only = 0; cursor_only <= 1; ++cursor_only) {
            prev = next;
            next.hdmi = (struct nv_rs_hdmi_output){0};
            next.hdmi_fb_format = 0;
            mock_new_ps = cursor_only ? NULL : &empty;
            mock_validate_calls = 0;
            assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
            assert(mock_validate_calls == 1 && mock_validate_last_fmt == fmt10.format);
            request.captured = true;
            assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
            assert(mock_confirmed_only && mock_validate_calls == 2 && !st.mode_changed);
            assert(next.hdmi.bpc == mock_output.bpc && next.hdmi.frl_rate == mock_output.frl_rate);
            assert(next.hdmi.source_10bpc && !request.hdmi_modeset && !request.hdmi_retry);
            prim.state = &empty;
            crtc.cursor = cursor_only ? &cursor : NULL;
            submit_calls = 0;
            nv_rs_crtc_atomic_flush_kms(&crtc, &request.base, &dummy_kms);
            assert(submit_calls == 1 && submitted.enable && !submitted.hdmi_modeset);
            assert(submitted.connector_type == NV_RS_KMS_CONN_HDMI && submitted.dpy_id == 0x2000U);
            assert(!submitted.fb_width && !submitted.fb_height);
            assert(!submitted.primary_mem && !submitted.primary_dma_addr);
            assert(submitted.fb_format == fmt10.format && submitted.fb_format == mock_validate_last_fmt);
            assert(submitted.cursor_mem == (cursor_only ? &image : NULL));
            assert(crtc.nv.hw_cursor_fb_id == (cursor_only ? cursor_fb.base.base.id : 0));
            request.captured = false;
        }
    }
    crtc.cursor = NULL;
    struct mock_sg mapped = { .nents = 1, .sgl = &gem };
    struct mock_gem imported = { .kind = NV_RS_GEM_DMABUF, .import_sgt = &mapped };
    struct nv_rs_drm_fb dma_fb = {
        .base = { .format = &fmt10, .width = 2560, .height = 1440, .offsets = {4096} },
        .nv_gem = &imported,
    };
    struct drm_plane_state dma_ps = { .fb = &dma_fb.base, .visible = true };
    prim.state = &dma_ps;
    nv_rs_crtc_atomic_flush_kms(&crtc, &request.base, &dummy_kms);
    assert(submitted.primary_dma_valid && !submitted.primary_dma_addr && submitted.fb_offset == 4096);
    assert(submitted.fb_modifier == NV_RS_DRM_MOD_INVALID);
    st.adjusted_mode = m;
    prim.state = &ps8;
    mock_new_ps = &ps10;

    request.base.allow_modeset = true;
    assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
    assert(next.hdmi.bpc == 10 && st.mode_changed && request.hdmi_modeset);
    assert(request.hdmi_retry == 0x2000U && !mock_confirmed_only);
    request.hdmi_retry = 0;
    assert(mock_validate_last_fmt == fmt10.format);
    mock_new_ps = &ps8;
    mock_pending_deep_color = st.mode_changed = request.hdmi_modeset = false;
    prev.hdmi = (struct nv_rs_hdmi_output){ .bpc = 10, .frl_rate = 3 };
    mock_output = prev.hdmi;
    st.async_flip = true;
    crtc.nv.timed_out.primary = &fb8;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);
    crtc.nv.timed_out.primary = NULL;
    crtc.nv.timed_out.off_pending = true;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);
    crtc.nv.timed_out.off_pending = false;
    assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
    assert(next.hdmi.bpc == 10 && next.hdmi.frl_rate == 3 && !st.mode_changed);
    assert(mock_confirmed_only && next.has_route_snapshot && next.route_conn_idx == 0);
    assert(next.route_info.type == NV_RS_KMS_CONN_HDMI && next.route_info.sor_index == nv_conn.info.sor_index);
    assert(request.hdmi_checked == 0x2000U && request.hdmi_route[13] == ((1ULL << 40) | 0x2000U));
    mock_output.frl_rate = 4;
    prev.base.active = true;
    prev.hdmi_fb_format = fmt8.format;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EBUSY);
    mock_output = (struct nv_rs_hdmi_output){ .bpc = 8 };
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EBUSY);
    st.async_flip = false;
    request.captured = true;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EBUSY);
    assert(mock_confirmed_only);
    assert(!st.mode_changed && !request.hdmi_modeset);
    request.captured = false;
    /* The sink changed under a plain flip: retry, the request is not at fault. */
    request.base.allow_modeset = false;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EBUSY);
    assert(!st.mode_changed && !request.hdmi_modeset);
    mock_validate_rc = -EINVAL;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EBUSY);
    /* A new surface format is the request's own doing. */
    mock_new_ps = &ps10;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);
    mock_new_ps = &ps8;
    /* So is a new mode, unless the check before the commit took it. */
    request.base.allow_modeset = st.needs_modeset = true;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);
    request.captured = true;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EBUSY);
    request.captured = st.needs_modeset = false;
    mock_validate_rc = 0;
    assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
    assert(st.mode_changed && request.hdmi_modeset && next.hdmi.bpc == 8);
    request.captured = true;
    assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
    request.captured = st.mode_changed = request.hdmi_modeset = false;
    /* An 8 bpc output can still change its source depth. */
    prev.hdmi = mock_output;
    mock_output.source_10bpc = 1;
    assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
    assert(st.mode_changed && request.hdmi_modeset);
    /* A failed asynchronous modeset never installed the submitted link. */
    prev.hdmi = mock_output;
    struct nv_rs_drm_connector *port = &mock_nv_dev.connectors[0];
    int fence = 0;
    struct drm_pending_vblank_event event = { .base.fence = &fence };
    port->base.dev = &ddev;
    /* A rejected DP flip reports the error through its out-fence without
     * setting the HDMI link status. Keep the ordinary vblank event. */
    st.event = &event;
    nv_rs_crtc_finish_flip(&crtc, &st, port, -EBUSY, false);
    assert(!st.event && fence == -EBUSY && armed == 1 && !sent);
    assert(!port->hdmi_failed && !port->hdmi_status_work.queued);
    armed = fence = 0;
    st.event = &event;
    nv_rs_crtc_finish_flip(&crtc, &st, port, -ESTALE, true);
    assert(!st.event && sent == 1 && !armed && last_fence == -ESTALE);
    assert(port->hdmi_failed && port->hdmi_status_work.queued && !hotplug);
    nv_rs_hdmi_status_work(&port->hdmi_status_work);
    assert(status == DRM_LINK_STATUS_BAD && hotplug == 1);
    st.mode_changed = request.hdmi_modeset = false;
    st.async_flip = true;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EBUSY);
    st.async_flip = false;
    assert(!nv_rs_crtc_atomic_check(&crtc, &request.base));
    assert(st.mode_changed && request.hdmi_modeset);
    /* A flip checked before the failure cannot clear the fault just
     * because the previous Window reservation left the timing intact. */
    st.mode_changed = false;
    port->hdmi_status_work.queued = false;
    nv_rs_crtc_finish_flip(&crtc, &st, port, 0, true);
    assert(port->hdmi_failed && !port->hdmi_status_work.queued);
    st.mode_changed = true;
    /* No fence, then a successful retry before the pending worker runs. */
    port->hdmi_status_work.queued = false;
    event.base.fence = NULL;
    st.event = &event;
    nv_rs_crtc_finish_flip(&crtc, &st, port, -EIO, true);
    assert(!st.event && sent == 2 && !armed && port->hdmi_status_work.queued);
    st.event = &event;
    nv_rs_crtc_finish_flip(&crtc, &st, port, 0, true);
    assert(!st.event && !port->hdmi_failed && armed == 1);
    nv_rs_hdmi_status_work(&port->hdmi_status_work);
    assert(status == DRM_LINK_STATUS_GOOD && hotplug == 1);
    /* A commit without an event still needs recovery. Removal suppresses work. */
    port->hdmi_status_work.queued = false;
    nv_rs_crtc_finish_flip(&crtc, &st, port, -EIO, true);
    assert(port->hdmi_failed && port->hdmi_status_work.queued);
    unplugged = true;
    nv_rs_hdmi_status_work(&port->hdmi_status_work);
    assert(hotplug == 1 && status == DRM_LINK_STATUS_GOOD);
    st.mode_changed = request.hdmi_modeset = false;
    mock_validate_rc = -EINVAL;
    mock_nv_dev.connectors[0].info.type = 3U;
    mock_validate_calls = 0U;

    /* A reclassified output needs its own validation even if the primary
     * surface and timing have not changed. */
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);
    assert(mock_validate_calls == 1U && mock_validate_last_fmt == 0x34325258U);
    prev.hdmi = (struct nv_rs_hdmi_output){ 0 };
    mock_validate_calls = 0U;

    /* 8bpc -> 10bpc without needs_modeset keeps the programmed link depth (SD-1964c). */
    mock_new_ps = &ps10;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == 0);
    assert(mock_validate_calls == 0U);

    /* A modeset still validates the new framebuffer format. */
    mock_validate_calls = 0U;
    st.needs_modeset = true;
    assert(nv_rs_crtc_atomic_check(&crtc, &request.base) == -EINVAL);
    assert(mock_validate_calls == 1U && mock_validate_last_fmt == fmt10.format);
    return 0;
}
"""

DISABLE_ORDER_HEADER = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define __iomem
#define NV_RS_KMS_MAX_HEADS 4U
static int nv_rs_kms_lock;
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define NVDISP_CORE_HEAD_BASE 0x2000U
struct nv_rs_kms_mode_timings { u32 hdisplay; };
struct nv_rs_dp_dsc_plan { u32 dsc_enabled; };
struct nv_rs_modeset_dma_buf { void *cpu_va; };
struct nv_rs_kms_head_state {
    bool hw_active;
    bool hw_detach_pending;
    bool hw_disable_cleanup_pending;
    u32  hw_pending_cleanup_dpy_mask;
    u32  hw_dpy_id, hw_sor;
    bool hw_dsc_enabled;
    struct nv_rs_dp_dsc_plan hw_dsc_plan;
    u64  hw_cursor_handle_id;
    u32  hw_cursor_w;
    bool hw_10bpc;
    struct nv_rs_kms_mode_timings hw_mode;
    bool hw_win_off;
    bool hw_audio_active;
    u32 hw_audio_dpy_id, hw_audio_cleanup_dpy_id;
    bool crc_notifier_ready;
};
struct nv_rs_kms_device {
    bool hw_channels_ready, dp_manual_enabled;
    u32 ca_boot_dpy, ca_boot_head;
    struct { u32 core_channel_class; } caps;
    void __iomem *disp_bar0;
    bool notify_ready;
    struct nv_rs_modeset_dma_buf core_pb;
    u32 core_put;
    u32 dsc_teardown_sink_mask;
    u32 hdmi_pending_disable_mask;
    u32 dsc_teardown_fec_mask;
    u32 dsc_teardown_fec_ready_mask;
    u32 dsc_teardown_sleep_mask;
    u32 dsc_disconnected_mask;
    u32 dp_link_down_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
};
struct nv_rs_kms_head_commit {
    u32 head;
    u32 enable;
    u32 dpy_id;
    u32 fb_format;
    struct nv_rs_kms_mode_timings mode;
};

#define NVDISP_CORE_WIN_SET_CTRL_BASE 0x1000U
#define NVDISP_HEAD_SET_CTRL_CURSOR   0x009cU
#define NVDISP_HEAD_SET_CRC_CONTROL   0x0184U
#define NVDISP_HEAD_SET_CONTEXT_DMA_CRC 0x0180U
#define NVDISP_HEAD_SET_DISPLAY_ID0   0x0020U
#define NVDISP_CORE_UPDATE            0x0200U

static bool mock_make_room_ok = true;
static bool mock_idle_ok = false;
static bool mock_teardown_ok = true;
static u32  make_room_calls = 0;
static u32  mock_room = 0;
static u32  teardown_calls = 0;
static u32  kickoff_calls = 0;
static bool saw_cursor_disable_push = false;
static bool cursor_disable_before_kickoff = false;

static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {
    (void)c; (void)pb; (void)put;
    make_room_calls++;
    mock_room = n;
    return mock_make_room_ok;
}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {
    (void)pb; *put += 8U;
    if ((m & 0x3ffU) == NVDISP_HEAD_SET_CTRL_CURSOR && d == 0xcfU)
        saw_cursor_disable_push = true;
}
static u32 nvdisp_cursor_ctrl_disabled(struct nv_rs_kms_device *dev) { (void)dev; return 0xcfU; }
static u32 audio_pre_modeset_heads;
static void kms_audio_disable_head(struct nv_rs_kms_device *dev, struct nv_rs_kms_head_state *hs, bool pre_modeset) {
    u32 bit = 1U << (hs - dev->heads);
    audio_pre_modeset_heads = pre_modeset ? audio_pre_modeset_heads | bit : audio_pre_modeset_heads & ~bit;
}
static void nvdisp_pb_kickoff(void *c, u32 put) {
    (void)c; (void)put;
    if (saw_cursor_disable_push)
        cursor_disable_before_kickoff = true;
    kickoff_calls++;
}
static bool nvdisp_pb_wait_idle(void *c, u32 put) { (void)c; (void)put; return mock_idle_ok; }
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *dev, u32 dpy_id) {
    teardown_calls++;
    if (!mock_teardown_ok && (dev->dsc_teardown_sink_mask & dpy_id) != 0U) {
        /* Simulate GPU FEC & 0x120 succeeding while sink 0x160 stays pending. */
        dev->dsc_teardown_fec_mask &= ~dpy_id;
        dev->dsc_teardown_fec_ready_mask &= ~dpy_id;
        return false;
    }
    dev->dsc_teardown_sink_mask &= ~dpy_id;
    dev->dsc_teardown_fec_mask &= ~dpy_id;
    dev->dsc_teardown_fec_ready_mask &= ~dpy_id;
    return true;
}
"""


def extract_function(source: str, signature: str) -> str:
    start = 0
    while True:
        start = source.index(signature, start)
        brace = source.find("{", start)
        semi = source.find(";", start)
        if brace < 0:
            raise ValueError(f"no body for {signature!r}")
        if 0 <= semi < brace:
            start = semi + 1
            continue
        depth = 0
        i = brace
        n = len(source)
        in_str = None
        in_line_comment = False
        in_block_comment = False
        while i < n:
            ch = source[i]
            nxt = source[i + 1] if i + 1 < n else ""
            if in_line_comment:
                if ch == "\n":
                    in_line_comment = False
            elif in_block_comment:
                if ch == "*" and nxt == "/":
                    in_block_comment = False
                    i += 1
            elif in_str is not None:
                if ch == "\\":
                    i += 1
                elif ch == in_str:
                    in_str = None
            else:
                if ch == "/" and nxt == "/":
                    in_line_comment = True
                    i += 1
                elif ch == "/" and nxt == "*":
                    in_block_comment = True
                    i += 1
                elif ch in ('"', "'"):
                    in_str = ch
                elif ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                    if depth == 0:
                        return source[start:i + 1]
            i += 1
        raise ValueError(f"unterminated body for {signature!r}")


def kms_fail_macro(source):
    start = source.index("#define kms_fail(")
    line_end = source.index("\n", start)
    line = source[start:line_end]
    if line.rstrip().endswith("\\"):
        return extract_block(source, "#define kms_fail(", "\t})\n")
    return (
        "#ifndef pr_warn_ratelimited\n"
        "#define pr_warn_ratelimited(...) ((void)0)\n"
        "#endif\n"
        "#ifndef NV_RS_FAIL\n"
        "#define NV_RS_FAIL(module, rc, fmt, ...) \\\n"
        "\t({ pr_warn_ratelimited(module \": %s: \" fmt \"\\n\", __func__, ##__VA_ARGS__); (rc); })\n"
        "#endif\n"
        + line
        + "\n"
    )



# For probes that check only the order of the core detach and the DSC teardown.
DETACH_WINDOW_STUB = "static void kms_hw_detach_window(struct nv_rs_kms_device *dev, u32 head) { (void)dev; (void)head; }"


def detach_head_core(source, detach_window=DETACH_WINDOW_STUB):
    return "\n".join((
        "#define NVDISP_CORE_SOR_SET_CTRL_BASE 0x0300U\n#define NVDISP_SOR_NONE 0xffffffffU",
        detach_window,
        # The real wait for the notifier is tested in tests/offline/test_modeset_crc_capture.py.
        # Here mock_idle_ok = false, too, stands for an update that never latches.
        extract_block(source, "#define KMS_CORE_SYNC_BYTES", "\n"),
        extract_block(source, "#define NVDISP_CORE_SET_NOTIFIER_CONTROL", "\n"),
        "#define jiffies 0UL",
        "#define msecs_to_jiffies(ms) ((unsigned long)(ms))",
        "static bool mock_latch_ok = true;",
        "static u32 latch_waits;",
        "static bool kms_core_update_sync(struct nv_rs_kms_device *dev, unsigned long limit) {",
        "    u32 n; assert(limit != 0UL); latch_waits++;",
        "    for (n = 8U; n < KMS_CORE_SYNC_BYTES; n += 8U) /* its other methods, for the ring space */",
        "        nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_NOTIFIER_CONTROL, 0U);",
        "    nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_UPDATE, 0x1U);",
        "    nvdisp_pb_kickoff(dev->disp_bar0, dev->core_put);",
        "    return nvdisp_pb_wait_idle(dev->disp_bar0, dev->core_put) && mock_latch_ok; }",
        extract_function(source, "static void ca_independent_core_update("),
        extract_function(source, "static bool ca_firmware_head("),
        extract_function(source, "static inline bool nvdisp_core_is_c9_plus("),
        extract_function(source, "static inline u32 nvdisp_head_base("),
        extract_function(source, "static int kms_hw_detach_head_core("),
    ))


def detach_window(source):
    return "\n".join((
        extract_block(source, "#define NVDISP_WIN_COMMIT_BYTES", "\n"),
        *(extract_function(source, signature) for signature in (
            "static bool nvdisp_poll_eq(", "static bool nvdisp_win_wait_off(",
            "static void __iomem *kms_hw_window_ctrl(", "static bool kms_wait_window(",
            "static bool kms_hw_window_usable(", "static void kms_hw_push_window_off(",
            "static void kms_hw_kick_window_update(", "static void kms_hw_detach_window(")),
    ))


def drm_route_abi(drm):
    abi = MODESET_SOURCE.with_name("nv_rs_kms_abi.h").read_text()
    return "\n".join((
        extract_block(abi, "#define NV_RS_KMS_ELD_MAX_BYTES", "\n"),
        extract_block(drm, "struct nv_rs_conn_eld_state {", "};"),
        extract_block(drm, "struct nv_rs_drm_crtc_state {", "};"),
        extract_function(drm, "static inline struct nv_rs_drm_crtc_state *\nto_nv_crtc_state("),
        r"""
struct nv_rs_drm_connector {
    struct drm_connector base;
    struct nv_rs_kms_connector_info info, pending_info;
    struct nv_rs_conn_eld_state route_eld, pending_eld;
    int route_lock;
    bool has_pending_route, hdmi_failed;
    struct work_struct hdmi_status_work;
};
#define spin_lock(p) do { assert(!*(p)); *(p) = 1; } while (0)
#define spin_unlock(p) do { assert(*(p)); *(p) = 0; } while (0)
#define spin_lock_irqsave(l, f) do { (f) = 0; spin_lock(l); } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(f); spin_unlock(l); } while (0)
""",
        extract_function(drm, "static void nv_rs_conn_apply_eld_candidate("),
        extract_function(drm, "static bool nv_rs_conn_refresh_route("),
    ))


def commit_abi(drm):
    return "\n".join((
        """
#define NV_RS_KMS_MAX_HEADS 4U
#include <stddef.h>
#define container_of(p, t, f) ((t *)((char *)(p) - offsetof(t, f)))
""",
        extract_block(drm, "struct nv_rs_drm_scanout {", "};"),
        extract_block(drm, "struct nv_rs_drm_commit {", "};"),
        extract_function(drm, "static struct nv_rs_drm_commit *nv_rs_to_commit("),
    ))


CLOSE_CHANNEL_FIELDS = r"""
#define NV_KMS_H_CORE_CH 0x00080020U
#define NV_KMS_H_WIN_CH_BASE 0x00080030U
#define NV_KMS_H_CURSOR_CH_BASE 0x00080040U
    void __iomem *disp_bar0, *disp_fe;
    struct nv_rs_modeset_dma_buf core_pb, notify_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    bool rm_disp_ready, core_ch_ready, notify_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
"""


def close_device(source):
    signature = "static void kms_put_device_locked(struct nv_rs_kms_device *dev)\n{"
    return extract_function(source, signature) + "\n" + extract_function(source, "static void kms_close_device(")


def close_dependencies(source):
    # Both probes run without an FE mapping. Unexpected MMIO writes or
    # DMA parking must fail. The open probe models individual channel frees.
    return r"""
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
#define detach_pushbuf true
#define atomic_read(p) (*(p))
#define atomic64_read(p) (*(p))
#define nv_rs_irq_stats_dump() ((void)0)
#define nv_rs_modeset_dma_park(...) abort()
#define nv_rs_modeset_gsp_detach_pushbuf(...) (abort(), 0U)
#define writel(...) abort()
#define udelay(us) ((void)(us))
#define usleep_range(lo, hi) ((void)(lo), (void)(hi))
#define pr_warn_ratelimited pr_info
#include <stdarg.h>
#include <stdio.h>
static unsigned int channel_failures;
static bool core_detach_info, win0_detach_debug;
static void channel_log(bool info, const char *fmt, ...) {
    if (!strstr(fmt, "teardown detach ") && !strstr(fmt, "teardown free "))
        return;
    char message[128];
    va_list args;
    va_start(args, fmt);
    vsnprintf(message, sizeof(message), fmt, args);
    va_end(args);
    if (info)
        channel_failures++;
    if (strstr(message, "teardown detach core class=0xc67d rc=0x65\n"))
        core_detach_info = info;
    if (strstr(message, "teardown detach win 0 rc=0x0\n"))
        win0_detach_debug = !info;
}
#define pr_info(...) channel_log(true, __VA_ARGS__)
#define pr_debug(...) channel_log(false, __VA_ARGS__)
static void nv_rs_rmapi_kernel_open_lendable(u32 g, bool on) { (void)g; (void)on; }
static u32 nv_rs_idle_get(u32 g) { (void)g; return 0; }
static void nv_rs_idle_put_all(u32 taken) { (void)taken; }
static bool kms_hdmi_drain_pending_disable(struct nv_rs_kms_device *d, u32 skip) { (void)d; (void)skip; return true; }
static u32 readl(const void *p) { return *(const u32 *)p; }
/* Kept only from the FE block, which these probes never reach without an FE mapping. */
static void kms_save_disp_instmem(u32 gpu_id, u32 cfg, u32 addr) {
    (void)gpu_id; (void)cfg; (void)addr;
    abort();
}
static void list_splice_init(struct list_head *from, struct list_head *to) {
    if (!list_empty(from)) {
        struct list_head *first = from->next, *last = from->prev;
        first->prev = to;
        last->next = to->next;
        to->next->prev = last;
        to->next = first;
        INIT_LIST_HEAD(from);
    }
}
/* These close fixtures allocate no scanout memory. */
static void kms_release_retained_mem_list(struct list_head *list, u32 gpu_id) {
    assert(list_empty(list) && gpu_id != 0U);
}
static void kms_bar1_restore_cursor_del_locked(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {
    (void)d; (void)e;
    abort();
}
static u32 released_client;
static void nv_rs_modeset_dma_release_client(u32 gpu, u64 session_id, u32 client) {
    (void)session_id;
    assert(gpu == 0x10U);
    released_client = client;
}
""" + "\n".join((
        extract_function(source, "static void kms_dma_release("),
        extract_function(source, "static void kms_retained_session_release("),
        extract_function(source, "static void kms_retire_retained_sessions("),
    ))


class ModesetDpDscTests(unittest.TestCase):
    def _run_probe(self, probe: Path, case_name: str, *, cwd: str | Path | None = None, timeout: float = 15) -> None:
        try:
            subprocess.run([str(probe)], cwd=cwd, check=True, timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            raise self.failureException(f"{case_name} probe timed out after {timeout}s") from exc

    def test_run_probe_timeout_names_case(self) -> None:
        with mock.patch.object(subprocess, "run", side_effect=subprocess.TimeoutExpired(["probe"], 15)):
            with self.assertRaisesRegex(AssertionError, "demo_case probe timed out after 15s"):
                self._run_probe(Path("probe"), "demo_case")

    def test_dp14_dsc_link_training_teardown_rollback_and_core_push(self):
        source = MODESET_SOURCE.read_text()
        self.assertIn("if (dp_manual_at_init)", source)

        defines = "\n".join(
            line for line in source.splitlines()
            if line.startswith((
                "#define NV0073_CMD_DP",
                "#define NV0073_DP_",
                "#define NV0073_DP2X_CMD_",
                "#define NV_ERR_BUSY_RETRY",
                "#define NV_ERR_TIMEOUT",
                "#define NV_DPCD_REV",
                "#define NV_DPCD_MAX_",
                "#define NV_DPCD_MAIN_",
                "#define NV_DPCD14_",
                "#define NV_DPCD20_",
                "#define NV0073_CMD_DFP",
                "#define NV0073_CMD_SYSTEM_GET_CONNECT",
                "#define KMS_DP_RX_CAPS_",
                "#define NV5070_CMD_SET_SOR_FLUSH_MODE",
                "#define NVDISP_HEAD_SET_DSC_",
                "#define NVDISP_HEAD_DSC_",
                "#define NVDISP_SOR_PROTO_",
            ))
        )
        structs = extract_block(
            source,
            "struct nv_rs_dp_dsc_mode {",
            "\tu32 pps[32];\n};",
        )
        funcs = [
            kms_fail_macro(source),
            extract_function(source, "static struct mutex *kms_dp_aux_mutex("),
            extract_function(source, "static bool kms_set_sor_flush_mode_gsp("),
            extract_function(source, "static inline bool kms_dp_head_is_live("),
            extract_function(source, "static bool kms_dp2x_run_stages_gsp("),
            extract_function(source, "static bool kms_train_dp2x_uhbr_gsp("),
            extract_function(source, "static bool kms_query_dp_caps_gsp("),
            extract_function(source, "static void kms_dp_log_connect_state("),
            extract_function(source, "static int kms_dp_sink_index("),
            extract_function(source, "static void kms_dp_log_caps("),
            extract_function(source, "static void kms_dp_sink_make_fake("),
            extract_function(source, "static u32 kms_dp_sink_bump_obs_locked("),
            extract_function(source, "static u32 kms_dp_sink_begin_obs("),
            extract_function(source, "static inline bool kms_dp_link_down_test("),
            extract_function(source, "static inline void kms_dp_link_down_set("),
            extract_function(source, "static inline void kms_dp_link_down_clear("),
            extract_function(source, "static bool kms_dp_sink_store_checked("),
            extract_function(source, "static void kms_dp_sink_store("),
            extract_function(source, "static void kms_dp_sink_load("),
            extract_function(source, "static inline bool kms_dp_aux_is_ack("),
            extract_function(source, "static inline bool kms_dp_aux_status_retryable("),
            extract_function(source, "static u32 kms_dp_aux_xfer_once_gsp("),
            extract_function(source, "static bool kms_dp_aux_transfer_gsp("),
            extract_function(source, "static u32 kms_dp_main_link_ctrl_gsp("),
            extract_function(source, "static bool kms_dp_write_power_state_locked("),
            extract_function(source, "static bool kms_dp_configure_fec_gsp("),
            extract_function(source, "static bool kms_dp_set_sink_dsc_enable_gsp("),
            extract_function(source, "static bool kms_dp_clear_sink_fec_ready_gsp("),
            extract_function(source, "static bool kms_enable_dp_manual_mode_gsp("),
            extract_function(source, "static bool kms_dp_config_stream_sst_gsp("),
            extract_function(source, "static u32 kms_dp14_norm_link_bw("),
            extract_function(source, "static u64 kms_dp14_uncomp_cap_mbps("),
            extract_function(source, "static u64 kms_dp14_uncomp_cap_bps_margin("),
            extract_function(source, "static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,\n\t\t\t\t    u32 fec_bits, u32 fec_ready_bits)\n{"),
            extract_function(source, "static u32 kms_dp_pending_dsc_mask_locked("),
            extract_function(source, "static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev)\n{"),
            extract_function(source, "static void kms_dp_clear_disconnected("),
            extract_function(source, "static void kms_dp_mark_sleep_restore("),
            extract_function(source, "static bool kms_dp_wake_if_down_locked("),
            extract_function(source, "static bool kms_dp_restore_sleep_locked("),
            extract_function(source, "static bool kms_dp_teardown_dsc_locked_ex("),
            extract_function(source, "static bool kms_dp_teardown_dsc_locked("),
            extract_function(source, "static bool kms_dp_select_sst_rate("),
            extract_function(source, "static u32 kms_dp_ctrl_gsp("),
            extract_function(source, "static bool kms_dp_notify_lt_send("),
            extract_function(source, "static u32 kms_dp_ornament_cmd("),
            extract_function(source, "static u32 kms_dp_ctrl_train("),
            extract_function(source, "static void kms_dp_fake_train_locked("),
            extract_function(source, "static int kms_dp_read_rx_uhbr_mask_gsp("),
            extract_function(source, "static bool kms_dp_load_asleep_live_sink("),
            extract_function(source, "static bool kms_dp_keep_live_caps_while_asleep("),
            extract_function(source, "static void kms_dp_refresh_sink_caps_locked("),
            extract_function(source, "static void kms_dp_refresh_sink_caps_gsp("),
            extract_function(source, "static bool kms_train_dp_link_locked("),
            extract_function(source, "static bool kms_dp_prepare_modeset_power_locked("),
            extract_function(source, "static bool kms_train_dp_link_gsp("),
            extract_function(source, "static void kms_hw_push_dsc_core("),
        ]

        ffi_source = MODESET_FFI_SOURCE.read_text()
        calc_wm_fn = extract_block(
            ffi_source,
            "#[unsafe(no_mangle)]\n#[inline(never)]\npub unsafe extern \"C\" fn nv_rs_modeset_calc_dp_sst_watermark(",
            "Err(_) => -34, // -ERANGE\n    }\n}",
        )
        rust_probe = f"""#![allow(dead_code)]
mod le;
pub mod gpu {{
    pub mod dp_dsc;
}}
mod nv_rs_core {{
    pub use crate::gpu;
}}
use core::slice;

unsafe extern "C" {{
    fn c_test_main() -> i32;
}}

{calc_wm_fn}

fn main() {{
    std::process::exit(unsafe {{ c_test_main() }});
}}
"""
        program = "\n\n".join([MOCK_HEADER, defines, structs, MOCK_PLANNER, *funcs, TEST_MAIN])
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            (tmp_path / "le.rs").symlink_to(LE_SOURCE)
            (tmp_path / "gpu").mkdir()
            (tmp_path / "gpu/dp_dsc.rs").symlink_to(DP_DSC_SOURCE)
            (tmp_path / "probe.rs").write_text(rust_probe)
            probe_obj = tmp_path / "probe.o"
            probe = tmp_path / "dp_dsc_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-fPIC", "-c", "-x", "c",
                 f"-I{ROOT / 'kernel-open/nvidia-modeset'}", "-", "-o", probe_obj],
                input=program,
                text=True,
                check=True,
            )
            subprocess.run(
                [
                    host_rustc(),
                    "--edition=2024",
                    tmp_path / "probe.rs",
                    "-C",
                    f"link-arg={probe_obj}",
                    "-o",
                    probe,
                ],
                cwd=ROOT,
                check=True,
            )
            self._run_probe(probe, "dp14_dsc_link_training", cwd=tmp)

    def test_drm_atomic_check_31bit_single_head_pclk_limit(self):
        drm_source = DRM_SOURCE.read_text()
        timings_helper = extract_function(drm_source, "static void nv_rs_drm_mode_to_kms_timings(")
        pclk_helper = extract_function(drm_source, "static bool nv_rs_drm_pclk_exceeds_31bit_limit(")
        atomic_check = (extract_function(drm_source, "static int nv_rs_crtc_atomic_check_kms(") + "\n\n" +
                        extract_function(drm_source, "static int nv_rs_crtc_atomic_check("))
        mode_valid_typedef = extract_block(
            drm_source,
            "#ifdef NV_RS_HAVE_DRM_CONN_MODE_VALID_CONST",
            "#endif\n#else\ntypedef struct drm_display_mode nv_rs_drm_mode_valid_t;\n#endif",
        )
        conn_mode_valid = (extract_function(drm_source, "static enum drm_mode_status nv_rs_conn_mode_valid_kms(") +
                           "\n\n" +
                           extract_function(drm_source, "static enum drm_mode_status nv_rs_conn_mode_valid("))
        kms_abi = MODESET_SOURCE.with_name("nv_rs_kms_abi.h").read_text()
        program = "\n\n".join(
            [
                DRM_CLOCK_TEST_HEADER,
                commit_abi(drm_source),
                drm_route_abi(drm_source),
                DRM_CLOCK_TEST_OPS,
                extract_function(drm_source, "static bool nv_rs_window_unconfirmed("),
                extract_function(drm_source, "static bool nv_rs_conn_snapshot_eld_locked("),
                extract_function(drm_source, "static void nv_rs_conn_snapshot_route("),
                extract_function(drm_source, "static void nv_rs_conn_get_route_info("),
                extract_block(MODESET_SOURCE.with_name("nv_rs_surface_valid.h").read_text(),
                              "#define NV_RS_DRM_MOD_INVALID", "\n"),
                DRM_COMPLETION_MOCK,
                "typedef int32_t s32;",
                extract_block(kms_abi, "struct nv_rs_kms_head_commit {", "};"),
                DRM_FLUSH_MOCK,
                extract_function(drm_source, "static void nv_rs_conn_apply_route_and_fill_commit("),
                extract_function(drm_source, "static void nv_rs_hdmi_status_work("),
                extract_function(drm_source, "static void nv_rs_crtc_finish_flip("),
                extract_function(drm_source, "static void nv_rs_crtc_atomic_flush_kms("),
                timings_helper,
                pclk_helper,
                atomic_check,
                mode_valid_typedef,
                conn_mode_valid,
                DRM_CLOCK_TEST_MAIN,
            ]
        )
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "drm_clock_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                input=program,
                text=True,
                check=True,
            )
            self._run_probe(probe, "drm_atomic_check_31bit_pclk_limit", cwd=tmp)

    def test_hdmi_commit_retirement_waits_for_flip(self):
        drm = DRM_SOURCE.read_text()
        helpers = "\n".join(
            extract_function(drm, name)
            for name in ("static void nv_rs_put_scanout(", "static int nv_rs_crtc_submit(",
                         "static void nv_rs_atomic_commit_tail(")
        )
        program = r"""
#include <assert.h>
#include <stdbool.h>
#include <errno.h>
#include <stdint.h>
typedef unsigned int u32;
typedef uint64_t u64;
struct drm_device { bool complete, released; };
typedef struct { struct drm_device *dev; } nv_rs_drm_atomic_state_t;
""" + commit_abi(drm) + r"""
struct nv_rs_drm_crtc { u32 head; struct nv_rs_drm_scanout scanout, timed_out; };
struct drm_framebuffer { int refs; };
struct nv_rs_kms_device { int rc; };
#define NV_RS_KMS_CONN_HDMI 2U
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
struct nv_rs_drm_connector { bool hdmi_failed; };
struct nv_rs_kms_head_commit { bool enable, primary_mem, primary_dma_addr, hdmi_modeset, tearing; u32 connector_type; };
static struct drm_device dev;
static int submit(struct nv_rs_kms_device *kms, const struct nv_rs_kms_head_commit *c)
{
    return kms->rc;
}
static struct { int (*commit_head)(struct nv_rs_kms_device *, const struct nv_rs_kms_head_commit *); }
    nv_kms = { submit };
#define usleep_range(a, b) ((void)0)
#define ARRAY_SIZE(x) (sizeof(x) / sizeof((x)[0]))
#define drm_framebuffer_get(fb) ((fb)->refs++)
#define drm_framebuffer_put(fb) assert(dev.complete && (fb)->refs-- > 0)
#define drm_atomic_helper_commit_modeset_disables(d, s) ((void)0)
#define drm_atomic_helper_commit_modeset_enables(d, s) ((void)0)
#define drm_atomic_helper_commit_planes(d, s, flags) ((void)0)
#define drm_atomic_helper_fake_vblank(s) ((void)0)
#define drm_atomic_helper_commit_hw_done(s) ((void)0)
#define drm_atomic_helper_wait_for_flip_done(d, s) ((d)->complete = true)
#define drm_atomic_helper_cleanup_planes(d, s) do { \
    assert((d)->released); *(d) = (struct drm_device){0}; \
} while (0)
static void nv_rs_drm_release_hdmi(struct drm_device *d, nv_rs_drm_atomic_state_t *s)
{
    assert(d->complete);
    d->released = true;
}
""" + helpers + r"""
int main(void)
{
    struct nv_rs_drm_commit req = { .base.dev = &dev };
    struct nv_rs_drm_crtc crtc = { .head = 1 };
    struct nv_rs_kms_device kms = {0};
    struct nv_rs_kms_head_commit flip = { .enable = true, .primary_dma_addr = true }, off = {0};
    struct drm_framebuffer a = {0}, b = {0}, cursor = {0};
    struct nv_rs_drm_connector port = {0};
    flip.connector_type = NV_RS_KMS_CONN_HDMI;
    assert(!nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &a, &cursor, &port));
    nv_rs_atomic_commit_tail(&req.base);

    /* DRM drops the old plane states. The rejected flip and the failed
     * shutdown have not replaced either programmed surface. */
    kms.rc = -ESTALE;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &b, NULL, &port) == -ESTALE);
    nv_rs_atomic_commit_tail(&req.base);
    kms.rc = -EBUSY;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &off, NULL, NULL, NULL) == -EBUSY);
    nv_rs_atomic_commit_tail(&req.base);
    assert(a.refs == 1 && cursor.refs == 1 && !b.refs);

    /* Window UPDATE was submitted before the immediate flip timed out.
     * Either surface may still be in use after plane cleanup. */
    struct drm_framebuffer pending = {0}, pending_cursor = {0};
    flip.tearing = true;
    kms.rc = -ETIMEDOUT;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &pending,
                             &pending_cursor, &port) == -ETIMEDOUT);
    nv_rs_atomic_commit_tail(&req.base);
    assert(a.refs && cursor.refs && pending.refs && pending_cursor.refs);
    flip.tearing = false;

    /* A queued blocking flip passed its final check before the failure.
     * KMS would accept its unchanged timing, but it may not recover. */
    kms.rc = 0;
    port.hdmi_failed = true;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &b, NULL, &port) == -EINVAL);
    nv_rs_atomic_commit_tail(&req.base);
    assert(a.refs == 1 && cursor.refs == 1 && !b.refs);
    assert(pending.refs && pending_cursor.refs);
    kms.rc = -EBUSY;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &off, NULL, NULL, NULL) == -EBUSY);
    nv_rs_atomic_commit_tail(&req.base);
    assert(a.refs && cursor.refs && pending.refs && pending_cursor.refs);
    kms.rc = 0;

    /* Recovery disables and enables the same head in one atomic state. */
    flip.hdmi_modeset = true;
    /* The modeset flag does not make the preceding failed disable safe. */
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &b, NULL, &port) == -EBUSY);
    nv_rs_atomic_commit_tail(&req.base);
    assert(a.refs && cursor.refs && pending.refs && pending_cursor.refs && !b.refs);
    assert(!nv_rs_crtc_submit(&crtc, &req.base, &kms, &off, NULL, NULL, NULL));
    assert(!nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &b, NULL, &port));
    assert(a.refs == 1 && cursor.refs == 1 && b.refs == 1);
    assert(pending.refs && pending_cursor.refs);
    nv_rs_atomic_commit_tail(&req.base);
    assert(!pending.refs && !pending_cursor.refs);
    assert(!a.refs && !cursor.refs && b.refs == 1);

    /* A second tearing flip cannot overwrite the unconfirmed pair even
     * on a head without HDMI link status. */
    flip.connector_type = 0;
    flip.hdmi_modeset = false;
    flip.tearing = true;
    kms.rc = -ETIMEDOUT;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &a, &cursor, NULL) == -ETIMEDOUT);
    nv_rs_atomic_commit_tail(&req.base);
    kms.rc = 0;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &pending, NULL, NULL) == -EINVAL);
    nv_rs_atomic_commit_tail(&req.base);
    flip.tearing = flip.primary_dma_addr = false;
    /* A timed-out Window removal can follow the timed-out flip, with
     * a third cursor already submitted on Core. Later retries must
     * confirm this clear before submitting a different cursor. */
    struct drm_framebuffer off_cursor = {0};
    kms.rc = -ETIMEDOUT;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, NULL, &off_cursor, NULL) == -ETIMEDOUT);
    nv_rs_atomic_commit_tail(&req.base);
    assert(off_cursor.refs && a.refs && cursor.refs && b.refs);
    struct drm_framebuffer not_sent = {0};
    for (int i = 0; i < 3; ++i) {
        assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, NULL, &not_sent, NULL) == -ETIMEDOUT);
        nv_rs_atomic_commit_tail(&req.base);
        assert(!not_sent.refs && off_cursor.refs == 1 && crtc.timed_out.off_cursor == &off_cursor);
    }
    kms.rc = 0;
    assert(!nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, NULL, &pending_cursor, NULL));
    assert(off_cursor.refs == 1 && a.refs && cursor.refs && b.refs);
    nv_rs_atomic_commit_tail(&req.base);
    assert(!off_cursor.refs && !a.refs && !cursor.refs && !b.refs);
    assert(pending_cursor.refs == 1 && !pending.refs);
    flip.primary_dma_addr = true;
    assert(!nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &b, &pending_cursor, NULL));
    nv_rs_atomic_commit_tail(&req.base);
    assert(!a.refs && !cursor.refs && b.refs == 1 && pending_cursor.refs == 1);
    assert(!off_cursor.refs);

    /* A clear alone can time out. A new primary must not bypass the wait
     * or release the still-visible primary and either possible cursor. */
    flip.primary_dma_addr = false;
    kms.rc = -ETIMEDOUT;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, NULL, &off_cursor, NULL) == -ETIMEDOUT);
    nv_rs_atomic_commit_tail(&req.base);
    flip.primary_dma_addr = true;
    kms.rc = 0;
    assert(nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, &a, NULL, NULL) == -EBUSY);
    nv_rs_atomic_commit_tail(&req.base);
    assert(!a.refs && off_cursor.refs == 1 && b.refs == 1 && pending_cursor.refs == 1);

    /* A confirmed removal can retire the primary without a full CRTC
     * disable. The cursor stays visible and owns its reference. */
    flip.primary_dma_addr = false;
    assert(!nv_rs_crtc_submit(&crtc, &req.base, &kms, &flip, NULL, &pending_cursor, NULL));
    assert(b.refs);
    nv_rs_atomic_commit_tail(&req.base);
    assert(!b.refs && !off_cursor.refs && pending_cursor.refs == 1);
    assert(!nv_rs_crtc_submit(&crtc, &req.base, &kms, &off, NULL, NULL, NULL));
    nv_rs_atomic_commit_tail(&req.base);
    assert(!b.refs && !pending_cursor.refs);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "hdmi_retirement"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                input=program, text=True, check=True,
            )
            subprocess.run([probe], cwd=tmp, check=True)

    def test_head_disable_preserves_detach_before_dsc_teardown_and_forces_reattach(self):
        source = MODESET_SOURCE.read_text()
        mark_fn = extract_function(
            source, "static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,\n\t\t\t\t    u32 fec_bits, u32 fec_ready_bits)\n{"
        )
        pending_locked = extract_function(
            source, "static u32 kms_dp_pending_dsc_mask_locked(const struct nv_rs_kms_device *dev)\n{"
        )
        pending_fn = extract_function(
            source, "static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev)\n{"
        )
        needs_quiesce_fn = extract_function(
            source, "static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *hs)\n{"
        )
        drain_fn = (
            extract_function(source, "static void kms_dp_update_head_cleanup(")
            + "\n"
            + extract_function(source, "static bool kms_dp_dpy_owned_by_other_head(")
            + "\n"
            + extract_function(source, "static bool kms_dp_drain_head_pending_mask(")
        )
        quiesce_enable_fn = extract_function(
            source, "static int kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *dev,\n\t\t\t\t\t   u32 head, u32 new_dpy_id, bool audio_returns)\n{"
        )
        commit_fn = extract_function(source, "static int kms_hw_commit_head(")
        disable_block = extract_block(commit_fn, "\tif (!commit->enable) {", "\t\t\treturn (dp_ok && hdmi_ok) ? 0 : -EBUSY;\n\t\t}\n\t}")
        needs_modeset_stmt = extract_block(
            commit_fn,
            "\tneeds_modeset = !hs->hw_active ||",
            "sizeof(hs->hw_mode)) != 0;",
        )
        harness = f"""
{DISABLE_ORDER_HEADER}
{kms_fail_macro(source)}
{pending_locked}
{mark_fn}
{pending_fn}
{needs_quiesce_fn}
{detach_head_core(source)}
{drain_fn}
static bool kms_hdmi_drain_pending_disable(struct nv_rs_kms_device *d, u32 skip) {{ (void)d; (void)skip; return true; }}
{extract_function(source, "static bool kms_audio_returns(")}
{quiesce_enable_fn}
static int run_disable(struct nv_rs_kms_device *dev, struct nv_rs_kms_head_state *hs,
                       const struct nv_rs_kms_head_commit *commit) {{
    u32 head = commit->head;
{disable_block}
    return 0;
}}
static bool eval_needs_modeset(const struct nv_rs_kms_head_state *hs,
                               const struct nv_rs_kms_head_commit *commit) {{
    bool needs_modeset;
{needs_modeset_stmt}
    return needs_modeset;
}}
int main(void) {{
    struct nv_rs_kms_device dev;
    u32 dummy_bar0 = 0, dummy_pb = 0;
    struct nv_rs_kms_head_commit dis_commit = {{ .head = 0U, .enable = 0 }};
    struct nv_rs_kms_head_commit re_commit = {{
        .head = 0U, .enable = 1, .dpy_id = 0x2000U, .fb_format = 10U, .mode = {{ .hdisplay = 42U }}
    }};
    memset(&dev, 0, sizeof(dev));
    dev.hw_channels_ready = true;
    dev.caps.core_channel_class = 0xc77dU;
    dev.disp_bar0 = &dummy_bar0;
    dev.core_pb.cpu_va = &dummy_pb;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x2000U;
    dev.heads[0].hw_10bpc = true;
    dev.heads[0].hw_mode.hdisplay = 42U;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_dsc_plan.dsc_enabled = 1U;
    kms_dp_mark_dsc_cleanup(&dev, 0x2000U, 0x2000U, 0x2000U);

    /* A drained push buffer does not say that the head is off: with a notifier the detach waits until the update has
     * latched, on every core class. */
    {{
        struct nv_rs_kms_device d = dev;
        u32 before;
        d.caps.core_channel_class = 0xc57dU;
        d.heads[0].crc_notifier_ready = true;
        mock_idle_ok = true;
        mock_latch_ok = false;
        before = d.core_put;
        assert(kms_hw_detach_head_core(&d, 0U, false) == -ETIMEDOUT && latch_waits == 1U);
        assert(d.core_put - before <= mock_room);
        d.caps.core_channel_class = 0xc97dU;
        assert(kms_hw_detach_head_core(&d, 0U, false) == -ETIMEDOUT && latch_waits == 2U);
        mock_latch_ok = true;
        assert(kms_hw_detach_head_core(&d, 0U, false) == 0 && latch_waits == 3U);
        mock_idle_ok = false;
        make_room_calls = kickoff_calls = 0U;
        saw_cursor_disable_push = cursor_disable_before_kickoff = false;
    }}

    /* Before disable timeout, identical enable skips full modeset. */
    assert(!eval_needs_modeset(&dev.heads[0], &re_commit));
    /* A changed surface format is no modeset (stock divergence SD-1964c). */
    re_commit.fb_format = 0U;
    assert(!eval_needs_modeset(&dev.heads[0], &re_commit));
    re_commit.fb_format = 10U;

    /* 1. Core idle wait times out on DSC head: return -EBUSY without tearing down DSC/FEC
     * or powering off monitor, preserve link identity for disable retry, and set hw_detach_pending. */
    mock_make_room_ok = true;
    mock_idle_ok = false;
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == -ETIMEDOUT);
    assert(kickoff_calls == 1U && make_room_calls == 1U);
    assert(teardown_calls == 0U);
    assert(dev.heads[0].hw_detach_pending && !dev.heads[0].hw_disable_cleanup_pending);
    assert(dev.heads[0].hw_dsc_enabled && dev.heads[0].hw_dpy_id == 0x2000U);
    assert(dev.heads[0].hw_10bpc);
    assert(eval_needs_modeset(&dev.heads[0], &re_commit));

    /* 2. Core detach succeeds, but DSC teardown fails: return -EBUSY, mark confirmed-detach
     * cleanup pending, keep hw_dpy_id & pending sink mask intact. */
    mock_idle_ok = true;
    mock_teardown_ok = false;
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == -EBUSY);
    assert(kickoff_calls == 2U && make_room_calls == 2U && teardown_calls == 1U);
    assert(!dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending && dev.heads[0].hw_disable_cleanup_pending);
    assert(!dev.heads[0].hw_dsc_enabled && dev.heads[0].hw_dpy_id == 0x2000U);
    assert(dev.dsc_teardown_sink_mask == 0x2000U);
    assert(dev.dsc_teardown_fec_mask == 0U && dev.dsc_teardown_fec_ready_mask == 0U);
    assert(eval_needs_modeset(&dev.heads[0], &re_commit));

    /* 3. Cleanup-only retry resumes sink teardown WITHOUT reserving Core
     * ring space or submitting another Core detach (even when Core ring is full!). */
    mock_make_room_ok = false;
    mock_teardown_ok = true;
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == 0);
    assert(kickoff_calls == 2U && make_room_calls == 2U && teardown_calls == 2U);
    assert(!dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending && !dev.heads[0].hw_disable_cleanup_pending);
    assert(!dev.heads[0].hw_dsc_enabled && dev.heads[0].hw_dpy_id == 0U);
    assert(!dev.heads[0].hw_10bpc);
    assert(kms_dp_pending_dsc_mask(&dev) == 0U);

    /* 4. Uncompressed head whose Core detach times out sets hw_detach_pending and returns -EBUSY. */
    mock_make_room_ok = true;
    mock_idle_ok = false;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x0800U;
    dev.heads[0].hw_dsc_enabled = false;
    dev.heads[0].hw_detach_pending = false;
    dev.heads[0].hw_disable_cleanup_pending = false;
    dev.heads[0].hw_mode.hdisplay = 42U;
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == -ETIMEDOUT);
    assert(kickoff_calls == 3U && teardown_calls == 2U);
    assert(dev.heads[0].hw_detach_pending && !dev.heads[0].hw_disable_cleanup_pending);

    /* 4b. Uncompressed head (Core never started compressed scanout) with leftover pending DSC
     * cleanup from a failed DSC setup attempt: disable timeout STILL finishes leftover cleanup. */
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_dpy_id = 0x2000U;
    dev.heads[0].hw_dsc_enabled = false;
    dev.heads[0].hw_detach_pending = false;
    dev.heads[0].hw_disable_cleanup_pending = false;
    dev.dsc_teardown_sink_mask = 0x2000U;
    mock_idle_ok = false;
    mock_teardown_ok = true;
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == -ETIMEDOUT);
    assert(kickoff_calls == 4U && teardown_calls == 3U);
    assert(kms_dp_pending_dsc_mask(&dev) == 0U && dev.heads[0].hw_detach_pending);

    /* 5. Enable takeover (different display) & uncompressed switch (same display) require Core
     * detach confirmation first before any link control mutation. */
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x2000U;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_detach_pending = true;
    dev.dsc_teardown_sink_mask = 0U;
    dev.dsc_teardown_fec_mask = 0U;
    dev.dsc_teardown_fec_ready_mask = 0U;
    mock_idle_ok = false;
    assert(-ETIMEDOUT == kms_hw_quiesce_heads_for_enable(&dev, 0U, 0x0800U, false));
    assert(kickoff_calls == 5U && dev.heads[0].hw_detach_pending && dev.heads[0].hw_dsc_enabled);
    mock_idle_ok = true;
    assert(0 == kms_hw_quiesce_heads_for_enable(&dev, 0U, 0x0800U, false));
    assert(kickoff_calls == 6U && !dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending);
    assert(!dev.heads[0].hw_dsc_enabled && (kms_dp_pending_dsc_mask(&dev) & 0x2000U) == 0x2000U);

    /* Active compressed scanout switching to uncompressed on the SAME display detaches first too. */
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x2000U;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_detach_pending = false;
    dev.dsc_teardown_sink_mask = 0U;
    dev.dsc_teardown_fec_mask = 0U;
    dev.dsc_teardown_fec_ready_mask = 0U;
    mock_idle_ok = false;
    assert(-ETIMEDOUT == kms_hw_quiesce_heads_for_enable(&dev, 0U, 0x2000U, false));
    assert(kickoff_calls == 7U && dev.heads[0].hw_detach_pending && dev.heads[0].hw_dsc_enabled);
    mock_idle_ok = true;
    assert(0 == kms_hw_quiesce_heads_for_enable(&dev, 0U, 0x2000U, false));
    assert(kickoff_calls == 8U && !dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending);
    assert(!dev.heads[0].hw_dsc_enabled && (kms_dp_pending_dsc_mask(&dev) & 0x2000U) == 0x2000U);

    /* Another head still holding hw_detach_pending on commit->dpy_id is also quiesced before enable,
     * while retaining hw_dpy_id + hw_disable_cleanup_pending until the enabling head completes
     * link cleanup or takes Core ownership! */
    dev.heads[1].hw_active = true;
    dev.heads[1].hw_dpy_id = 0x2000U;
    dev.heads[1].hw_dsc_enabled = true;
    dev.heads[1].hw_detach_pending = true;
    assert(0 == kms_hw_quiesce_heads_for_enable(&dev, 0U, 0x2000U, false));
    assert(kickoff_calls == 9U && !dev.heads[1].hw_active && !dev.heads[1].hw_detach_pending);
    assert(!dev.heads[1].hw_dsc_enabled && dev.heads[1].hw_dpy_id == 0x2000U &&
           dev.heads[1].hw_disable_cleanup_pending);
    /* If head 0 fails before cleanup or taking ownership, head 1's disable STILL retries cleanup-only! */
    {{
        struct nv_rs_kms_head_commit dis1 = {{ .head = 1U, .enable = 0 }};
        u32 ko1 = kickoff_calls, td1 = teardown_calls;
        dev.dsc_teardown_sink_mask = 0x2000U;
        mock_teardown_ok = true;
        assert(run_disable(&dev, &dev.heads[1], &dis1) == 0);
        assert(kickoff_calls == ko1 && teardown_calls == td1 + 1U);
        assert(dev.heads[1].hw_dpy_id == 0U && !dev.heads[1].hw_disable_cleanup_pending);
    }}

    /* A running head without DSC is turned off before its link is trained again; so is another head on that display.
     * Only matching audio keeps its sound device. A detach that fails leaves the head marked as on. */
    {{
        u32 ko2 = kickoff_calls, lw = latch_waits;
        audio_pre_modeset_heads = 1U; /* the call for head 0 has to clear its bit */
        memset(dev.heads, 0, sizeof(dev.heads));
        dev.dsc_teardown_sink_mask = dev.dsc_teardown_fec_mask = dev.dsc_teardown_fec_ready_mask = 0U;
        dev.heads[0].hw_active = dev.heads[1].hw_active = true;
        dev.heads[0].hw_dpy_id = dev.heads[1].hw_dpy_id = 0x2000U;
        dev.heads[0].hw_audio_active = dev.heads[1].hw_audio_active = true;
        dev.heads[0].hw_audio_dpy_id = 0x0800U;
        dev.heads[1].hw_audio_dpy_id = 0x2000U;
        mock_idle_ok = false;
        assert(-ETIMEDOUT == kms_hw_quiesce_heads_for_enable(&dev, 0U, 0x2000U, true));
        assert(kickoff_calls == ko2 + 1U && dev.heads[0].hw_active && dev.heads[0].hw_detach_pending);
        mock_idle_ok = true;
        assert(0 == kms_hw_quiesce_heads_for_enable(&dev, 0U, 0x2000U, true));
        assert(kickoff_calls == ko2 + 3U && audio_pre_modeset_heads == 2U);
        assert(!dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending && dev.heads[0].hw_dpy_id == 0x2000U);
        assert(!dev.heads[1].hw_active && !dev.heads[1].hw_detach_pending && dev.heads[1].hw_dpy_id == 0x2000U);
        assert(kms_dp_pending_dsc_mask(&dev) == 0U);
        /* One wait for the failed detach and one per head that went off. */
        assert(latch_waits == lw + 3U);
        /* A head that is off, and one that runs another display, are left alone. */
        dev.heads[1].hw_active = true;
        dev.heads[1].hw_dpy_id = 0x0800U;
        assert(0 == kms_hw_quiesce_heads_for_enable(&dev, 0U, 0x2000U, false));
        assert(kickoff_calls == ko2 + 3U && dev.heads[1].hw_active);
        memset(&dev.heads[1], 0, sizeof(dev.heads[1]));
    }}

    /* Failed first DSC enable (hw_active=false, hw_dpy_id=0) whose rollback failed leaves
     * 0x2000 in hw_pending_cleanup_dpy_mask; even if another display (0x0800) later runs
     * on the same head, head disable still retains and retries 0x2000 without touching Core! */
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.heads[0].hw_pending_cleanup_dpy_mask = 0x2000U;
    dev.dsc_teardown_sink_mask = 0x2000U;
    u32 ko_before = kickoff_calls, td_before = teardown_calls;
    mock_teardown_ok = false;
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == -EBUSY);
    assert(kickoff_calls == ko_before && teardown_calls == td_before + 1U);
    assert(dev.heads[0].hw_pending_cleanup_dpy_mask == 0x2000U && !dev.heads[0].hw_active);
    mock_teardown_ok = true;
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == 0);
    assert(kickoff_calls == ko_before && teardown_calls == td_before + 2U);
    assert(dev.heads[0].hw_pending_cleanup_dpy_mask == 0U && kms_dp_pending_dsc_mask(&dev) == 0U);

    /* Confirmed disconnect before DSC head disable skips absent-sink AUX writes while still
     * marking/clearing source-side FEC and letting head disable finish without -EBUSY.
     * Also verifies NVDISP_HEAD_SET_CTRL_CURSOR disable is emitted before kickoff with CRC off. */
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.dsc_teardown_sink_mask = 0U;
    dev.dsc_teardown_fec_mask = 0U;
    dev.dsc_teardown_fec_ready_mask = 0U;
    dev.dsc_disconnected_mask = 0x2000U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x2000U;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].crc_notifier_ready = false;
    saw_cursor_disable_push = false;
    cursor_disable_before_kickoff = false;
    mock_idle_ok = true;
    mock_teardown_ok = false; /* sink=0 and fec_ready=0 so FEC succeeds even when sink would fail! */
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == 0);
    assert(cursor_disable_before_kickoff);
    assert(dev.dsc_teardown_sink_mask == 0U && dev.dsc_teardown_fec_ready_mask == 0U);
    assert(kms_dp_pending_dsc_mask(&dev) == 0U && !dev.heads[0].hw_active);

    /* Display A (0x2000) in hw_pending_cleanup_dpy_mask survives Display B (0x0800) running
     * on the same head; disabling Display B detaches it even if A's AUX
     * teardown still fails (-EBUSY), and a retry drains A. */
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.dsc_disconnected_mask = 0U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x0800U;
    dev.heads[0].hw_pending_cleanup_dpy_mask = 0x2000U;
    dev.dsc_teardown_sink_mask = 0x2000U;
    mock_teardown_ok = false;
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == -EBUSY);
    assert(dev.heads[0].hw_dpy_id == 0U && dev.heads[0].hw_pending_cleanup_dpy_mask == 0x2000U);
    mock_teardown_ok = true;
    assert(run_disable(&dev, &dev.heads[0], &dis_commit) == 0);
    assert(dev.heads[0].hw_pending_cleanup_dpy_mask == 0U && kms_dp_pending_dsc_mask(&dev) == 0U);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "disable_order_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "head_disable_detach_before_dsc_teardown", cwd=tmp)

    def test_close_device_quiesces_core_before_dsc_teardown(self):
        source = MODESET_SOURCE.read_text()
        mark_fn = extract_function(
            source, "static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,\n\t\t\t\t    u32 fec_bits, u32 fec_ready_bits)\n{"
        )
        pending_fn = extract_function(source, "static u32 kms_dp_pending_dsc_mask_locked(const struct nv_rs_kms_device *dev)\n{") + "\n" + extract_function(
            source, "static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev)\n{"
        )
        needs_quiesce_fn = extract_function(
            source, "static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *hs)\n{"
        )
        retain_block = extract_block(
            source,
            "#define NV_RS_KMS_MAX_RETAINED_DSC 32U",
            "nv_rs_retained_dsc_cleanups[NV_RS_KMS_MAX_RETAINED_DSC];",
        )
        retain_masks_fn = extract_function(source, "static void kms_dp_retain_masks_locked(")
        retain_fn = extract_function(source, "static void kms_dp_retain_pending_cleanups(")
        close_fn = close_device(source)
        harness = f"""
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
typedef int64_t s64;

#define __iomem
#define __user
#define U64_MAX (~0ULL)
#define pr_warn(...) ((void)0)
#define NV_RS_KMS_MAX_HEADS   4U
#define NV_KMS_H_DEVICE       0x00080001U
#define NV_KMS_H_NVDISPLAY    0x00080004U
#define NVDISP_CORE_HEAD_BASE 0x2000U
#define NVDISP_CORE_SOR_SET_CTRL_BASE 0x0300U
#define NVDISP_CORE_WIN_SET_CTRL_BASE 0x1000U
#define NVDISP_HEAD_SET_CTRL_CURSOR   0x009cU
#define NVDISP_HEAD_SET_CRC_CONTROL   0x0184U
#define NVDISP_HEAD_SET_CONTEXT_DMA_CRC 0x0180U
#define NVDISP_HEAD_SET_DISPLAY_ID0   0x0020U
#define NVDISP_CORE_UPDATE            0x0200U

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD(name) struct list_head name = {{ &(name), &(name) }}
static inline void INIT_LIST_HEAD(struct list_head *l) {{ l->next = l; l->prev = l; }}
static inline bool list_empty(const struct list_head *l) {{ return l->next == l; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    struct list_head *p = h->prev;
    n->next = h; n->prev = p; p->next = n; h->prev = n;
}}
static inline void list_del_init(struct list_head *e) {{
    if (e->next && e->prev) {{ e->next->prev = e->prev; e->prev->next = e->next; }}
    INIT_LIST_HEAD(e);
}}
static inline void list_del(struct list_head *e) {{ list_del_init(e); }}
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define list_for_each_entry(pos, head, member) \\
    for (pos = container_of((head)->next, __typeof__(*pos), member); \\
         &pos->member != (head); \\
         pos = container_of(pos->member.next, __typeof__(*pos), member))
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = container_of((head)->next, __typeof__(*pos), member), \\
         n = container_of(pos->member.next, __typeof__(*pos), member); \\
         &pos->member != (head); \\
         pos = n, n = container_of(n->member.next, __typeof__(*n), member))

struct nv_rs_kms_mem_entry {{ struct list_head link; }};
struct nv_rs_modeset_dma_buf {{ void *cpu_va; void *os_handle; }};
struct nv_rs_kms_retained_session {{
    struct list_head link;
    struct list_head retiring_link;
    bool retiring;
    u64 seq;
    u32 gpu_id;
    u64 dma_session_id;
    u32 h_client;
    u32 unquiesced_sink_mask;
    u32 unquiesced_fec_mask;
    u32 unquiesced_fec_ready_mask;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    struct list_head retained_mem_list;
}};
struct nv_rs_kms_head_state {{
    int vblank_enabled, hw_vblank_seq;
    u32 vblank_seq;
    int vblank_irq_slot;
    int vblank_work;
    bool hw_active;
    bool hw_detach_pending;
    bool hw_disable_cleanup_pending;
    u32  hw_pending_cleanup_dpy_mask;
    u32  hw_dpy_id, hw_sor;
    bool hw_dsc_enabled;
    bool hw_win_off;
    struct {{ u32 hdisplay; }} hw_mode;
    bool crc_notifier_ready;
    bool crc_stop_pending;
    u32  crc_notifier_ctxdma;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
}};
struct nv_rs_kms_device {{
    struct list_head link;
    struct list_head closing_link;
    u32 refcount;
    u32 gpu_id;
    u64 dma_session_id;
    u32 h_client;
    bool rm_open, rm_open_lendable;
    bool hw_channels_ready, dp_manual_enabled;
    u32 ca_boot_dpy, ca_boot_head;
    struct {{ u32 core_channel_class, window_channel_class, cursor_channel_class, disp_class; }} caps;
{CLOSE_CHANNEL_FIELDS}
    u32 dsc_teardown_sink_mask;
    u32 hdmi_pending_disable_mask;
    u32 dsc_teardown_fec_mask;
    u32 dsc_teardown_fec_ready_mask;
    u32 dsc_teardown_sleep_mask;
    u32 dsc_disconnected_mask;
    u32 dp_link_down_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_retained_session *session_retention;
    int hotplug_irq_slot, hotplug_work;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list;
    int fb_slot_ida;
    int scanout_bind_lock, commit_lock, retained_mem_lock, dp_aux_lock[32];
    struct list_head retained_mem_list;
}};
static void kms_audio_disable_head(struct nv_rs_kms_device *dev, struct nv_rs_kms_head_state *hs, bool pre_modeset) {{
    (void)dev; (void)hs; (void)pre_modeset;
}}

enum close_ev {{
    EV_CORE_DETACH = 1,
    EV_IOUNMAP,
    EV_RM_FREE_NVDISP,
    EV_DSC_TEARDOWN,
    EV_PWR_OFF,
    EV_RM_FREE_CLIENT,
}};

static enum close_ev ev_log[32];
static u32 ev_arg[32];
static u32 ev_n;
static bool mock_idle_ok = true;
static u32 mock_free_nvdisp_st = 0U;
static u32 mock_free_root_st = 0U;
static bool mock_teardown_ok = true;
static u32 dma_free_calls = 0U;

static void log_ev_push(enum close_ev e, u32 arg) {{
    assert(ev_n < 32U);
    ev_log[ev_n] = e;
    ev_arg[ev_n] = arg;
    ev_n++;
}}

static int nv_rs_kms_open_lock;
static int nv_rs_kms_lock;
static int nv_rs_kms_closing_lock;
static LIST_HEAD(nv_rs_kms_devices);
static LIST_HEAD(nv_rs_kms_closing_devices);
static LIST_HEAD(nv_rs_retained_session_list);
static LIST_HEAD(nv_rs_kms_retiring_sessions);
static int nv_rs_kms_close_wq;
static u64 nv_rs_retire_seq_gen = 0ULL;
static u64 atomic64_inc_return(u64 *v) {{ return ++(*v); }}
static void mutex_lock(int *m) {{ (void)m; }}
static void mutex_unlock(int *m) {{ (void)m; }}
static void mutex_destroy(int *m) {{ (void)m; }}
#define ARRAY_SIZE(x) (sizeof(x) / sizeof((x)[0]))
static void ida_destroy(int *i) {{ (void)i; }}
#define spin_lock_irqsave(l, f) do {{ (void)(l); (f) = 0; }} while (0)
#define spin_unlock_irqrestore(l, f) do {{ (void)(l); (void)(f); }} while (0)
static void wake_up_all(int *wq) {{ (void)wq; }}
static void atomic_set(int *v, int val) {{ *v = val; }}
static void nv_rs_modeset_unregister_irq_callback(u32 slot) {{ (void)slot; }}
static void cancel_delayed_work_sync(int *w) {{ (void)w; }}
static void cancel_work_sync(int *w) {{ (void)w; }}
#define kms_virtual_timer_fini(hs) ((void)(hs))
static void kms_cancel_vblank_waiters(struct nv_rs_kms_device *d, void *f, u32 h, bool a) {{
    (void)d; (void)f; (void)h; (void)a;
}}
static void kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {{
    (void)d; (void)e;
}}
static void iounmap(void __iomem *p) {{ (void)p; log_ev_push(EV_IOUNMAP, 0U); }}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{
    assert(b && b->os_handle != NULL);
    dma_free_calls++;
    memset(b, 0, sizeof(*b));
}}
static void nv_rs_modeset_close_gpu(u32 g, void *p) {{ (void)g; (void)p; }}
static void kfree(void *p) {{ free(p); }}
static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {{
    (void)c; (void)pb; (void)put; (void)n; return true;
}}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{
    (void)pb; (void)m; (void)d; *put += 8U;
}}
static u32 nvdisp_cursor_ctrl_disabled(struct nv_rs_kms_device *d) {{ (void)d; return 0xcfU; }}
static void nvdisp_pb_kickoff(void *c, u32 put) {{ (void)c; (void)put; }}
static bool nvdisp_pb_wait_idle(void *c, u32 put) {{
    (void)c; (void)put;
    log_ev_push(EV_CORE_DETACH, mock_idle_ok ? 1U : 0U);
    return mock_idle_ok;
}}
static u32 kms_rm_free_status(u32 root, u32 parent, u32 old) {{
    (void)root; (void)parent;
    if (old == NV_KMS_H_NVDISPLAY) {{
        log_ev_push(EV_RM_FREE_NVDISP, old);
        return mock_free_nvdisp_st;
    }}
    log_ev_push(EV_RM_FREE_CLIENT, old);
    return mock_free_root_st;
}}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *dev, u32 dpy_id) {{
    log_ev_push(EV_DSC_TEARDOWN, dpy_id);
    if (!mock_teardown_ok)
        return false;
    dev->dsc_teardown_sink_mask &= ~dpy_id;
    dev->dsc_teardown_fec_mask &= ~dpy_id;
    dev->dsc_teardown_fec_ready_mask &= ~dpy_id;
    return true;
}}

{mark_fn}
{pending_fn}
{needs_quiesce_fn}
{detach_head_core(source)}
{retain_block}
{retain_masks_fn}
{retain_fn}
{close_dependencies(source)}
{close_fn}

static struct nv_rs_kms_device *make_dev(u32 *bar0, u32 *pb) {{
    struct nv_rs_kms_device *d = calloc(1, sizeof(*d));
    assert(d != NULL);
    INIT_LIST_HEAD(&d->link);
    INIT_LIST_HEAD(&d->closing_link);
    INIT_LIST_HEAD(&d->mem_list);
    INIT_LIST_HEAD(&d->retained_mem_list);
    d->session_retention = calloc(1, sizeof(*d->session_retention));
    assert(d->session_retention != NULL);
    d->refcount = 1U;
    d->gpu_id = 0x10U;
    d->h_client = 0xc1d00000U;
    d->hw_channels_ready = true;
    d->caps.core_channel_class = 0xc77dU;
    d->caps.disp_class = 0xc770U;
    d->disp_bar0 = bar0;
    d->core_pb.cpu_va = pb;
    d->hotplug_irq_slot = -1;
    for (u32 i = 0; i < NV_RS_KMS_MAX_HEADS; i++)
        d->heads[i].vblank_irq_slot = -1;
    return d;
}}

int main(void) {{
    static u32 bar0[0x60000 / sizeof(u32)];
    u32 pb = 0;

    /* Case 1: Active DSC head on final close detaches Core -> iounmap -> frees NvDisplay ->
     * tears down DSC/FEC via NV_KMS_H_DISP_COMMON -> frees h_client. */
    ev_n = 0;
    mock_idle_ok = true;
    mock_free_nvdisp_st = 0U;
    mock_free_root_st = 0U;
    mock_teardown_ok = true;
    struct nv_rs_kms_device *d1 = make_dev(bar0, &pb);
    d1->heads[0].hw_active = true;
    d1->heads[0].hw_dsc_enabled = true;
    d1->heads[0].hw_dpy_id = 0x2000U;
    kms_close_device(d1);
    assert(latch_waits == 1U);
    assert(ev_n == 5U);
    assert(ev_log[0] == EV_CORE_DETACH && ev_arg[0] == 1U);
    assert(ev_log[1] == EV_IOUNMAP);
    assert(ev_log[2] == EV_RM_FREE_NVDISP);
    assert(ev_log[3] == EV_DSC_TEARDOWN && ev_arg[3] == 0x2000U);
    assert(ev_log[4] == EV_RM_FREE_CLIENT);

    /* Case 2: Stalled Core (wait_idle fails) STILL frees NvDisplay to quiesce Core/Window
     * channels inside RM before running DSC/FEC teardown! */
    ev_n = 0;
    mock_idle_ok = false;
    mock_free_nvdisp_st = 0U;
    mock_free_root_st = 0U;
    struct nv_rs_kms_device *d2 = make_dev(bar0, &pb);
    d2->heads[0].hw_active = true;
    d2->heads[0].hw_detach_pending = true;
    d2->heads[0].hw_dsc_enabled = true;
    d2->heads[0].hw_dpy_id = 0x2000U;
    kms_close_device(d2);
    assert(latch_waits == 2U);
    assert(ev_n == 5U);
    assert(ev_log[0] == EV_CORE_DETACH && ev_arg[0] == 0U);
    assert(ev_log[1] == EV_IOUNMAP);
    assert(ev_log[2] == EV_RM_FREE_NVDISP);
    assert(ev_log[3] == EV_DSC_TEARDOWN && ev_arg[3] == 0x2000U);
    assert(ev_log[4] == EV_RM_FREE_CLIENT);

    /* Case 3: Stalled Core AND failed NvDisplay free must SKIP DSC/FEC teardown for the
     * unquiesced display (0x2000) while still tearing down any already-detached display (0x0800);
     * when root FREE succeeds, 0x2000 becomes safe and is published to nv_rs_retained_dsc_cleanups. */
    ev_n = 0;
    mock_idle_ok = false;
    mock_free_nvdisp_st = 0x1fU;
    mock_free_root_st = 0U;
    memset(nv_rs_retained_dsc_cleanups, 0, sizeof(nv_rs_retained_dsc_cleanups));
    struct nv_rs_kms_device *d3 = make_dev(bar0, &pb);
    d3->heads[0].hw_active = true;
    d3->heads[0].hw_detach_pending = true;
    d3->heads[0].hw_dsc_enabled = true;
    d3->heads[0].hw_dpy_id = 0x2000U;
    d3->dsc_teardown_sink_mask = 0x0800U;
    kms_close_device(d3);
    assert(latch_waits == 3U);
    assert(ev_n == 5U);
    assert(ev_log[0] == EV_CORE_DETACH && ev_arg[0] == 0U);
    assert(ev_log[1] == EV_IOUNMAP);
    assert(ev_log[2] == EV_RM_FREE_NVDISP);
    assert(ev_log[3] == EV_DSC_TEARDOWN && ev_arg[3] == 0x0800U);
    assert(ev_log[4] == EV_RM_FREE_CLIENT);
    assert(nv_rs_retained_dsc_cleanups[0].active &&
           nv_rs_retained_dsc_cleanups[0].sink_mask == 0x2000U);

    /* Case 4 (Major C3Z44 + Minor C4IMv): Stalled Core + failed NvDisplay free + FAILED root FREE (0x56):
     * - Already-quiesced display 0x0800 (failed teardown) IS published to retained DSC.
     * - Unquiesced display 0x2000 is NOT published yet, and core_pb stays pinned!
     * - Once RM later confirms root FREE (0x57), kms_retire_retained_sessions() frees core_pb
     *   AND promotes 0x2000 DSC to retained cleanups! */
    ev_n = 0;
    dma_free_calls = 0U;
    mock_idle_ok = false;
    mock_free_nvdisp_st = 0x1fU;
    mock_free_root_st = 0x56U;
    mock_teardown_ok = false;
    memset(nv_rs_retained_dsc_cleanups, 0, sizeof(nv_rs_retained_dsc_cleanups));
    struct nv_rs_kms_device *d4 = make_dev(bar0, &pb);
    d4->core_pb.os_handle = (void *)0xdead0001ULL;
    d4->heads[0].hw_active = true;
    d4->heads[0].hw_detach_pending = true;
    d4->heads[0].hw_dsc_enabled = true;
    d4->heads[0].hw_dpy_id = 0x2000U;
    d4->dsc_teardown_sink_mask = 0x0800U;
    kms_close_device(d4);
    assert(latch_waits == 4U);
    assert(dma_free_calls == 0U && released_client == 0U);
    assert(!list_empty(&nv_rs_retained_session_list));
    assert(nv_rs_retained_dsc_cleanups[0].active &&
           nv_rs_retained_dsc_cleanups[0].sink_mask == 0x0800U); /* 0x2000 NOT published yet! */

    /* Retry while root FREE still fails: DMA stays pinned and 0x2000 stays gated. */
    kms_retire_retained_sessions(0x10U, true);
    assert(dma_free_calls == 0U && released_client == 0U && !list_empty(&nv_rs_retained_session_list));
    assert(nv_rs_retained_dsc_cleanups[0].sink_mask == 0x0800U);

    /* Once RM confirms teardown (0x57), core_pb frees and 0x2000 DSC becomes eligible! */
    mock_free_root_st = 0x57U;
    kms_retire_retained_sessions(0x10U, true);
    assert(dma_free_calls == 1U && list_empty(&nv_rs_retained_session_list));
    assert(released_client == 0xc1d00000U);
    assert(nv_rs_retained_dsc_cleanups[0].sink_mask == (0x0800U | 0x2000U));

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "close_quiesce_probe"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "close_device_quiesces_core_before_dsc_teardown", cwd=tmp)

    def test_disconnect_probe_generation_guards_new_dsc_cleanup(self):
        source = MODESET_SOURCE.read_text()
        abi = MODESET_SOURCE.with_name("nv_rs_kms_abi.h").read_text()
        drm = DRM_SOURCE.read_text()
        start = drm.index("static int nv_rs_drm_capture_signals(")
        handoff = drm[start:drm.index("static void nv_rs_crtc_atomic_enable(", start)]
        nv0073_macros = "\n".join(
            line
            for line in (source + abi).splitlines()
            if line.startswith("#define NV0073_CMD_SYSTEM_GET_")
            or line.startswith("#define NV0073_CMD_SPECIFIC_GET_")
            or line.startswith("#define NV0073_CMD_SPECIFIC_SET_HDMI_")
            or line.startswith("#define NV_KMS_H_DISP_COMMON ")
            or line.startswith("#define NVDISP_SOR_PROTO_")
            or line.startswith("#define NV_RS_KMS_SOR_PROTO_")
            or line.startswith("#define NV_RS_KMS_OR_TYPE_SOR ")
        )
        bump_fn = extract_function(
            source, "static u32 kms_dp_sink_bump_obs_locked("
        )
        mark_fn = extract_function(
            source, "static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,\n\t\t\t\t    u32 fec_bits, u32 fec_ready_bits)\n{"
        )
        pending_locked_fn = extract_function(
            source, "static u32 kms_dp_pending_dsc_mask_locked("
        )
        pending_fn = extract_function(
            source, "static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev)\n{"
        )
        is_dp_sig_fn = extract_function(source, "static bool kms_connector_is_dp_signal(")
        query_fn = "\n".join(
            extract_function(source, "static int " + name + "(")
            for name in ("kms_probe_connectors", "kms_query_connectors", "kms_drm_query_connectors")
        )
        harness = f"""
#include <assert.h>
/* The kernel accepts a one-argument static_assert. C11 needs a message. */
#undef static_assert
#define static_assert(expr) _Static_assert((expr), #expr)
#include <errno.h>
#include <stdlib.h>
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
#include <time.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define U32_MAX 0xffffffffU
#define BIT(n) (1U << (n))
#define min(a, b) ((a) < (b) ? (a) : (b))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define msleep(ms) ((void)(ms))
#define NV_RS_KMS_MAX_HEADS 4U
#define pr_warn(...) ((void)0)

{nv0073_macros}
#define NV_RS_KMS_CONN_DP                   1U
#define NV_RS_KMS_CONN_HDMI                 2U
#define NV_RS_KMS_CONN_EDP                  3U
#define NV_RS_OR_TYPE_SOR                   2U
#define NV_RS_KMS_EDID_MAX_BYTES 2048U
#define __ffs(n) __builtin_ctz(n)
#define is_power_of_2(n) ((n) && !((n) & ((n) - 1U)))
#define WARN_ON_ONCE(c) ((c) ? (abort(), 1) : 0)
static bool fail_edid_alloc;
#define kzalloc(n, flags) (fail_edid_alloc ? NULL : calloc(1, n))
#define kfree free
static const u8 nv_rs_virtual_edid[128];
struct nv0073_specific_get_edid_v2_params {{ u32 display_id, buffer_size; u8 edid_buffer[2048]; }};
{hdmi_abi()}
#include "dp_sink_caps.h"

struct nv0073_get_supported_params {{ u32 sub_device_instance, display_mask, display_mask_ddc; }};
struct nv0073_get_connect_state_params {{ u32 sub_device_instance, flags, display_mask, retry_time_ms; }};
struct nv0073_specific_get_type_params {{ u32 sub_device_instance, display_id, display_type; }};
struct nv0073_connector_entry {{ u32 index, type, location; }};
struct nv0073_specific_get_connector_data_params {{
    u32 sub_device_instance, display_id, flags, ddc_partners, count;
    struct nv0073_connector_entry data[4];
    u32 platform;
}};
struct nv_rs_kms_connector_info {{
    u32 dpy_id, physical_index, sor_index, possible_heads, type;
    u8 display_type, connected, internal;
    u32 physical_location, or_type, or_protocol, or_location;
    u32 ddc_partners;
}};
#define WRITE_ONCE(x, v) ((x) = (v))
struct nv_rs_kms_device {{
    u32 h_client;
    bool rm_disp_ready, hw_channels_ready;
    bool has_physical_connectors;
    bool connector_probe_ok;
    bool hdmi_drm;
    u32 num_heads;
    struct {{ u32 max_sors, core_channel_class; bool is_gsp_rm; }} caps;
    struct nv_rs_hdmi_sinks hdmi;
    struct nv_rs_hdmi_link hdmi_link[32], hdmi_edid_link[32];
    u32 dsc_teardown_sink_mask;
    u32 hdmi_pending_disable_mask;
    u32 dsc_teardown_fec_mask;
    u32 dsc_teardown_fec_ready_mask;
    u32 dsc_teardown_sleep_mask;
    u32 dsc_disconnected_mask;
    u32 dp_dpy_mask;
    u32 edp_dpy_mask;
    u32 hdmi_dpy_mask;
    u64 dsc_teardown_gen;
    u32 dp_sink_gen[32];
    pthread_mutex_t conn_probe_lock, commit_lock;
    pthread_mutex_t dp_aux_lock[32];
    u32 hdmi_changed, gpu_id, hotplug_dpy_mask, win_put[4];
    int dp_unplug_seq[32];
    struct nv_rs_kms_dp_sink dp_sink[32];
    struct work_struct {{ int unused; }} hotplug_work;
    struct nv_rs_kms_head_state {{
        u32 active, dpy_id, mode, flip_seq;
        bool hw_active;
        bool hw_detach_pending;
        bool hw_disable_cleanup_pending, hw_win_off, hw_win_off_unconfirmed;
        bool hw_audio_active;
        u32 hw_audio_cleanup_mask;
    }} heads[4];
}};

static pthread_mutex_t nv_rs_kms_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t nv_rs_dp_sink_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t *tracked_probe_lock = NULL;
static pthread_mutex_t bar_mtx = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t bar_cv = PTHREAD_COND_INITIALIZER;
static u32 conn_probe_waiters = 0U;
static void test_mutex_lock(pthread_mutex_t *m) {{
    if (m == tracked_probe_lock) {{
        if (pthread_mutex_trylock(m) == 0)
            return;
        pthread_mutex_lock(&bar_mtx);
        conn_probe_waiters++;
        pthread_cond_broadcast(&bar_cv);
        pthread_mutex_unlock(&bar_mtx);
        pthread_mutex_lock(m);
        pthread_mutex_lock(&bar_mtx);
        conn_probe_waiters--;
        pthread_mutex_unlock(&bar_mtx);
        return;
    }}
    pthread_mutex_lock(m);
}}
#define mutex_lock(m) test_mutex_lock(m)
#define mutex_unlock(m) pthread_mutex_unlock(m)
/* as the default virtual_display=1 */
static u32 kms_virtual_connector_count(const struct nv_rs_kms_device *dev) {{ return dev->has_physical_connectors ? 0U : 1U; }}
static u32 mock_connector = NV_RS_KMS_CONN_DP;
#define NV0073_CONN_TYPE_HDMI_A 0x61U
static bool fail_classification;
#define atomic_read(x) (*(x))
#define atomic_inc(x) (++*(x))
#define atomic_or(v, x) (*(x) |= (v))
#define atomic_xchg(x, v) __atomic_exchange_n((x), (v), __ATOMIC_SEQ_CST)
#define nv_rs_modeset_broadcast_hotplug_event(gpu, id) ((void)(id))
#define down_read(s) ((void)0)
#define up_read(s) ((void)0)
static bool nv_rs_drm_cbs_set;
static struct {{ void (*hotplug)(u32,u32); }} nv_rs_drm_cbs;
static u32 hpd_during_set, hpd_during_hold;
static u8 tmds_5mhz = 120;
static u32 sink_calls, sink_caps, sink_error, edid_error, frl_calls, expected_rate;
static u32 kms_map_nv0073_connector_type(u32 t, u32 dt, u8 *internal) {{
    (void)dt; *internal = 0U; return t == NV0073_CONN_TYPE_HDMI_A ? NV_RS_KMS_CONN_HDMI : mock_connector;
}}
static void kms_query_connector_or_info(struct nv_rs_kms_device *dev,
                                        struct nv_rs_kms_connector_info *c) {{
    (void)dev; c->or_type = 0U; c->or_protocol = 0xffffffffU; c->or_location = 0U;
}}

{bump_fn}
{mark_fn}
{pending_locked_fn}
{pending_fn}

/* Probe refreshes sink caps and, when dp_manual_at_init is set, sends
 * SET_MANUAL_DISPLAYPORT. This fixture keeps the parameter off and stubs both
 * helpers so the disconnect-generation assertions do not depend on AUX. */
static bool dp_manual_at_init;
static bool kms_enable_dp_manual_mode_gsp(struct nv_rs_kms_device *dev)
{{
    (void)dev;
    return true;
}}
static u32 refreshed;
static void kms_dp_refresh_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					 bool connected, u32 gen)
{{
    (void)dev;
    assert(gen);
    if (connected)
        refreshed |= dpy_id;
}}
static void kms_refresh_standalone_hdmi_locked(struct nv_rs_kms_device *dev, u32 mask);
static void kms_recheck_hdmi_locked(struct nv_rs_kms_device *dev, u32 mask);

#define pr_info(...) ((void)0)
#define lockdep_assert_held(l) ((void)(l))
{extract_function(source, "static int kms_dp_sink_index(")}
{extract_function(source, "static u32 kms_dp_sink_begin_obs(")}
{kms_fail_macro(source)}
static void kms_vblank_sem_start(struct nv_rs_kms_head_state *hs) {{ (void)hs; }}
#undef container_of
#define container_of(p, t, f) ((t *)((char *)(p) - offsetof(t, f)))
{extract_function(source, "static void kms_hotplug_work_fn(")}
#define queue_work(wq, w) kms_hotplug_work_fn(w) /* no AUX sequence runs here, so the work runs at once */
{extract_function(source, "static void kms_hotplug_irq_trampoline(")}
{extract_function(source, "static struct mutex *kms_dp_aux_mutex(").replace("struct mutex", "pthread_mutex_t")}

static struct nv_rs_kms_device *active_dev;
static u32 mock_supported_mask = 0x2000U;
static u32 mock_connected_mask = 0x0000U;
static bool mock_interleave_arm_cleanup = false;

/* Pthread barriers for both reversed completion order and reversed sample order (C3Z5C). */
static int bar_mode = 0; /* 1 = pause first GET_CONNECT_STATE, 2 = pause first GET_SUPPORTED */
static bool first_paused = false;
static bool allow_first = false;
static u32 conn_sample_seq = 0U;
static u32 first_sample_val = 0U;
static u32 second_sample_val = 0U;

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 size) {{
    (void)h_client; (void)h_object; (void)size;
    /* Independently verify production wire opcodes (0x00730107 GET_SUPPORTED, 0x00730108 GET_CONNECT_STATE). */
    if (cmd == 0x00730107U) {{
        ((struct nv0073_get_supported_params *)params)->display_mask = mock_supported_mask;
        pthread_mutex_lock(&bar_mtx);
        if (bar_mode == 2 && !first_paused) {{
            first_paused = true;
            pthread_cond_broadcast(&bar_cv);
            while (!allow_first)
                pthread_cond_wait(&bar_cv, &bar_mtx);
        }}
        pthread_mutex_unlock(&bar_mtx);
        return 0U;
    }}
    if (cmd == 0x00730108U) {{
        u32 sampled;
        pthread_mutex_lock(&bar_mtx);
        if (bar_mode == 1 && !first_paused) {{
            sampled = first_sample_val;
            conn_sample_seq++;
            first_paused = true;
            pthread_cond_broadcast(&bar_cv);
            while (!allow_first)
                pthread_cond_wait(&bar_cv, &bar_mtx);
        }} else if (bar_mode == 1 || bar_mode == 2) {{
            sampled = (conn_sample_seq == 0U) ? first_sample_val : second_sample_val;
            conn_sample_seq++;
        }} else {{
            sampled = mock_connected_mask;
        }}
        pthread_mutex_unlock(&bar_mtx);
        ((struct nv0073_get_connect_state_params *)params)->display_mask = sampled;
        if (mock_interleave_arm_cleanup && active_dev) {{
            mock_interleave_arm_cleanup = false;
            active_dev->dsc_disconnected_mask &= ~0x2000U;
            kms_dp_mark_dsc_cleanup(active_dev, 0x2000U, 0U, 0x2000U);
        }}
        return 0U;
    }}
    if (cmd == NV0073_CMD_SPECIFIC_GET_CONNECTOR) {{
        if (fail_classification)
            return 0x55U;
        struct nv0073_specific_get_connector_data_params *p = params;
        p->count = 1;
        p->data[0].type = mock_connector;
        return 0U;
    }}
    if (cmd == NV0073_CMD_SPECIFIC_GET_EDID_V2) {{
        struct nv0073_specific_get_edid_v2_params *reply = params;
        u8 *e = reply->edid_buffer;
        reply->buffer_size = 256;
        memset(e + 1, 0xff, 6);
        e[126] = 1;
        const u8 cta[] = {{2, 3, 12, 0, 0x67, 0xd8, 0x5d, 0xc4, 1, tmds_5mhz, 0x80, 0}};
        memcpy(e + 128, cta, sizeof(cta));
        for (u32 i = 0; i < 127; ++i) {{
            e[127] -= e[i];
            e[255] -= e[128 + i];
        }}
        return edid_error;
    }}
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG) {{
        const u32 expected[] = {{ 0, 0x2000U, expected_rate, 0 }};
        assert(cmd == 0x73029a && h_object == NV_KMS_H_DISP_COMMON && size == 16);
        assert(!memcmp(expected, params, size));
        frl_calls++;
        return sink_error;
    }}
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS) {{
        const u32 *args = params;
        assert(cmd == 0x730293 && h_object == NV_KMS_H_DISP_COMMON && size == 12);
        assert(args[0] == 0 && args[1] == 0x2000U);
        sink_calls++;
        sink_caps = args[2];
        atomic_or(hpd_during_set, &active_dev->hdmi_changed);
        hpd_during_set = 0;
        return sink_error;
    }}
    assert(cmd != NV0073_CMD_SYSTEM_GET_SUPPORTED && cmd != NV0073_CMD_SYSTEM_GET_CONNECT_STATE);
    return 0U;
}}

{is_dp_sig_fn}

{extract_function(source, "static bool kms_train_hdmi_frl_gsp(")}
{extract_function(source, "static void kms_flush_hdmi_sinks_locked(")}
{extract_function(source, "static bool kms_hdmi_hpd_pending(")}
{extract_function(source, "static void kms_expire_hdmi_locked(")}
{extract_function(source, "static u64 kms_hdmi_route(")}
/* Let the IRQ mark a replacement immediately after Rust acquires the pins. */
static int hold_with_hpd(struct nv_rs_hdmi_sinks *s, u32 mask, bool hold, bool probed) {{
    int rc = nv_rs_nvkms_hdmi_hold(s, mask, hold, probed);
    if (!rc && hold) {{
        atomic_or(hpd_during_hold, &active_dev->hdmi_changed);
        hpd_during_hold = 0;
    }}
    return rc;
}}
#define nv_rs_nvkms_hdmi_hold hold_with_hpd
{extract_function(source, "static int kms_hold_hdmi(")}
#undef nv_rs_nvkms_hdmi_hold
static bool idle_ref, wake_failed;
static u32 nv_rs_idle_get(u32 gpu) {{
    assert(!idle_ref && gpu == active_dev->gpu_id);
    idle_ref = true;
    return 1;
}}
static int nv_rs_idle_enter_gpu(u32 gpu, u32 *awake) {{
    *awake = nv_rs_idle_get(gpu);
    return wake_failed ? -EIO : 0;
}}
static void nv_rs_idle_put_all(u32 awake) {{
    assert(awake == 1 && idle_ref);
    idle_ref = false;
}}
{extract_function(source, "static int kms_wake(")}
{extract_function(source, "static int kms_awake_hold_hdmi(")}
{extract_function(source, "static void kms_update_hdmi_sinks_locked(")}
{query_fn}

#define __iomem
struct nv_rs_kms_head_commit {{ u32 head, dpy_id, mode, connector_type; bool enable; }};
static void kms_audio_disable_head(struct nv_rs_kms_device *dev, struct nv_rs_kms_head_state *hs, bool pre_modeset) {{
    (void)dev;
    assert(!pre_modeset && !hs->hw_audio_active && hs->hw_audio_cleanup_mask);
    hs->hw_audio_cleanup_mask = 0U;
}}
static u32 hw_calls;
static int kms_hw_commit_head(struct nv_rs_kms_device *dev,
                    const struct nv_rs_kms_head_commit *c, void **w, u32 *put) {{
    (void)dev; (void)c; (void)w; (void)put;
    hw_calls++;
    return 0;
}}
#define kms_dp_adopt_retained_cleanups_locked(dev) ((void)0)
#define kms_virtual_set_period(hs) ((void)0)
#define kms_finish_window_clear(d,c) 0
#define kms_wait_window(d,c,p,o) true
{extract_function(source, "static int kms_commit_head(")}
{extract_function(source, "static bool kms_set_hdmi_edid(")}
{extract_function(source, "static void kms_dp_sink_record_edid_war(")}
{extract_function(source, "static int kms_fetch_edid_rm_locked(")}
{extract_function(source, "static int kms_read_edid(")}
{extract_function(source, "static int kms_observe_hdmi_edid_locked(")}
{extract_function(source, "static void kms_refresh_standalone_hdmi_locked(")}
{extract_function(source, "static void kms_recheck_hdmi_locked(")}
{extract_function(source, "static int kms_get_edid(")}
{extract_function(source, "static int kms_drm_get_edid(")}

static int sample_drm_edid(struct nv_rs_kms_device *dev, u32 id, u8 *edid, u32 size, u32 *len) {{
    u64 generation;
    int rc = kms_drm_get_edid(dev, id, edid, size, len, &generation);
    assert(kms_set_hdmi_edid(dev, id, edid, rc ? 0 : *len, generation));
    return rc;
}}

/* Simulate the atomic helper handoff. Its asynchronous commit tail runs
 * after the submitter returns, possibly after another connector probe. */
struct drm_connector {{ u32 mask; }};
struct drm_crtc {{ u32 head; }};
struct drm_crtc_state {{ bool active; u32 connector_mask; }};
{drm_route_abi(drm)}
typedef struct {{ bool async_update; struct nv_rs_drm_crtc_state crtc[2]; }} nv_rs_drm_atomic_state_t;
struct nv_rs_drm_device {{
    struct nv_rs_kms_device *kms_dev;
    u32 num_heads, num_connectors;
    struct {{ struct drm_crtc base; }} crtcs[2];
    struct nv_rs_drm_connector connectors[2];
}};
struct drm_device {{ struct nv_rs_drm_device *priv; }};
static struct {{
    int (*hold_hdmi)(struct nv_rs_kms_device *, u32, bool, u32, u32, const u64 *);
}} nv_kms;
#define to_nv_drm_dev(dev) ((dev)->priv)
#define drm_connector_mask(c) ((c)->mask)
#define drm_atomic_get_new_crtc_state(s, c) (&(s)->crtc[(c)->head].base)
static int check_error, queue_error;
static u32 check_calls, queue_calls;
static int readers;
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *nv, int *idx) {{
    assert(!readers);
    *idx = ++readers;
    return nv->kms_dev;
}}
static void nv_rs_kms_exit(int idx) {{ assert(idx == 1 && readers == 1); readers--; }}
static int guarded_hold(struct nv_rs_kms_device *kms, u32 mask, bool hold, u32 retry,
                        u32 checked, const u64 *route) {{
    assert(readers == 1 && kms && !idle_ref);
    int rc = kms_awake_hold_hdmi(kms, mask, hold, retry, checked, route);
    assert(!idle_ref);
    return rc;
}}
static int nv_rs_crtc_atomic_check_kms(struct drm_crtc *crtc, nv_rs_drm_atomic_state_t *state,
                                       struct nv_rs_kms_device *kms) {{
    (void)state;
    assert(readers == 1 && kms && crtc->head == 1);
    check_calls++;
    return check_error;
}}
static int drm_atomic_helper_commit(struct drm_device *dev, nv_rs_drm_atomic_state_t *state, bool nb) {{
    (void)dev; (void)state; (void)nb;
    assert(!readers);
    queue_calls++;
    return queue_error;
}}
{commit_abi(drm)}
{handoff}

static void *probe_thread_fn(void *arg) {{
    struct nv_rs_kms_connector_info conns[4];
    u32 count = 0U;
    assert(kms_drm_query_connectors((struct nv_rs_kms_device *)arg, conns, 4U, &count) == 0 && count == 1U);
    return NULL;
}}

int main(void) {{
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_connector_info conns[4];
    u32 count = 0U;

    memset(&dev, 0, sizeof(dev));
    pthread_mutex_init(&dev.conn_probe_lock, NULL);
    pthread_mutex_init(&dev.commit_lock, NULL);
    dev.h_client = 0xc1d00000U;
    dev.rm_disp_ready = true;
    dev.hw_channels_ready = true;
    dev.num_heads = 4U;
    dev.caps.max_sors = 4U;
    active_dev = &dev;
    dev.caps.is_gsp_rm = true;
    dev.caps.core_channel_class = 0xc67dU;

    u8 edid[NV_RS_KMS_EDID_MAX_BYTES];
    u32 len;
    mock_connected_mask = mock_supported_mask;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(dev.hdmi_drm);
    assert(!kms_get_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(sink_calls == 0); /* DP */
    mock_connector = NV_RS_KMS_CONN_HDMI;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    /* Raw NVKMS queries are observational even before DRM has a sample. */
    assert(!kms_get_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(len && !sink_calls && !dev.hdmi_link[13].max_tmds_mhz);
    edid_error = 1;
    assert(kms_get_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len) == -ENODATA);
    assert(!sink_calls);
    edid_error = 0;
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(sink_calls == 1 && sink_caps == 5 && dev.hdmi_link[13].max_tmds_mhz == 600);
    struct nv_rs_hdmi_link link = dev.hdmi_link[13];
    /* C671 SET_HDMI_FRL_CONFIG forwards both three-lane codes. */
    link.max_tmds_mhz = 165;
    link.max_frl_rate = 1;
    struct nv_rs_hdmi_output out = nv_rs_nvkms_hdmi_mode_output_for_core(link, 297000, 3840, 4400, false, true,
                                              dev.caps.core_channel_class);
    assert(out.bpc == 8 && out.frl_rate == 1);
    expected_rate = 1;
    assert(kms_train_hdmi_frl_gsp(&dev, mock_connected_mask, out.frl_rate));
    link.max_tmds_mhz = 340;
    link.max_frl_rate = 2;
    out = nv_rs_nvkms_hdmi_mode_output_for_core(link, 593410, 3840, 4400, true, true,
                                              dev.caps.core_channel_class);
    assert(out.bpc == 8 && out.frl_rate == 2 && out.source_10bpc);
    expected_rate = 2;
    assert(kms_train_hdmi_frl_gsp(&dev, mock_connected_mask, out.frl_rate));
    link.max_tmds_mhz = 600;
    link.max_frl_rate = 3;
    expected_rate = 3;
    out = nv_rs_nvkms_hdmi_mode_output_for_core(link, 742500, 3840, 4400, false, true,
                                              dev.caps.core_channel_class);
    assert(out.bpc == 8 && out.frl_rate == 3);
    assert(kms_train_hdmi_frl_gsp(&dev, mock_connected_mask, out.frl_rate));
    sink_error = 1;
    assert(!kms_train_hdmi_frl_gsp(&dev, mock_connected_mask, out.frl_rate));
    out = nv_rs_nvkms_hdmi_mode_output_for_core(link, 1000000, 3840, 4400, false, true,
                                              dev.caps.core_channel_class);
    assert(!out.bpc && !out.frl_rate);
    assert(!kms_train_hdmi_frl_gsp(&dev, mock_connected_mask, out.frl_rate));
    assert(frl_calls == 4);
    /* A routine reprobe between flips must not depend on a second SET.
     * Firmware would now refuse the call, but the live link still fits. */
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(sink_calls == 1 && dev.hdmi_link[13].max_tmds_mhz == 600);
    out = nv_rs_nvkms_hdmi_mode_output_for_core(dev.hdmi_link[13], 593410, 3840, 4400, false, true,
                                              dev.caps.core_channel_class);
    assert(out.bpc == 8 && !out.frl_rate);
    /* A new character rate with the same SET flags still changes the link. */
    tmds_5mhz = 80;
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    tmds_5mhz = 120;
    assert(sink_calls == 2 && !dev.hdmi_link[13].max_tmds_mhz);
    sink_error = 0;
    edid_error = 1;
    assert(sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len) == -ENODATA);
    assert(sink_calls == 3 && !sink_caps);
    edid_error = 0;
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    mock_connected_mask = 0;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(sink_calls == 5 && !sink_caps && !dev.hdmi_link[13].max_tmds_mhz);
    /* A removed display ID disappears from GET_SUPPORTED entirely, so
     * the connector classification loop never visits the old HDMI slot. */
    mock_connected_mask = mock_supported_mask;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    fail_edid_alloc = true;
    assert(sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len) == -ENOMEM);
    assert(!len && !dev.hdmi_link[13].max_tmds_mhz && !sink_caps);
    fail_edid_alloc = false;
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(sink_calls == 8 && dev.hdmi_link[13].max_tmds_mhz == 600);
    sink_error = 0x56;
    mock_supported_mask = 0;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(sink_calls == 9 && !sink_caps && !dev.hdmi.connected);
    assert(!dev.hdmi_link[13].max_tmds_mhz);
    /* A rejected RM clear survives loss of the display ID and is retried once. */
    sink_error = 0;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(sink_calls == 10 && !sink_caps);
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(sink_calls == 10);
    assert(!dev.hdmi_link[13].max_tmds_mhz);
    mock_supported_mask = 0x2000U;
    mock_connected_mask = mock_supported_mask;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    struct nv_rs_drm_device nv = {{.kms_dev = &dev, .num_heads = 2, .num_connectors = 2}};
    struct drm_device drm = {{.priv = &nv}};
    nv.crtcs[1].base.head = 1;
    nv.connectors[0].base.mask = 1;
    nv.connectors[0].info.type = NV_RS_KMS_CONN_DP;
    nv.connectors[0].info.dpy_id = 1U;
    nv.connectors[1].base.mask = 4;
    nv.connectors[1].info = conns[0];
    nv_rs_drm_atomic_state_t checked = {{0}};
    for (u32 i = 0; i < 2; ++i) {{
        checked.crtc[i].base.active = true;
        checked.crtc[i].base.connector_mask = nv.connectors[i].base.mask;
        checked.crtc[i].has_route_snapshot = true;
        checked.crtc[i].route_conn_idx = i;
        checked.crtc[i].route_info = nv.connectors[i].info;
    }}
    struct nv_rs_drm_commit state = {{.base = checked}};
    nv_kms.hold_hdmi = guarded_hold;
    wake_failed = true;
    assert(nv_rs_drm_commit_checked(&drm, &state.base, true) == -EIO);
    assert(!queue_calls && !dev.hdmi.pins[13] && !readers);
    wake_failed = false;
    /* Reprobe between the CRTC check and commit. Switching to DP must
     * not bypass both the HDMI hold and the held recheck. */
    nv.connectors[1].info.type = NV_RS_KMS_CONN_DP;
    assert(nv_rs_drm_commit_checked(&drm, &state.base, true) == -EBUSY);
    nv.connectors[1].info = conns[0];
    nv.connectors[1].info.sor_index++;
    assert(nv_rs_drm_commit_checked(&drm, &state.base, true) == -EBUSY);
    assert(!readers && !queue_calls && !state.hdmi_pins && !state.captured);
    nv.connectors[1].info = conns[0];
    nv.kms_dev = NULL;
    assert(nv_rs_drm_commit_checked(&drm, &state.base, true) == -ENODEV);
    assert(!readers && !queue_calls && !state.hdmi_pins && !state.captured);
    nv.kms_dev = &dev;
    check_error = -EINVAL;
    assert(nv_rs_drm_commit_checked(&drm, &state.base, true) == -EINVAL);
    assert(!queue_calls && !dev.hdmi.pins[13]);
    check_error = 0;
    queue_error = -ENOMEM;
    assert(nv_rs_drm_commit_checked(&drm, &state.base, false) == -ENOMEM);
    assert(queue_calls == 1 && !dev.hdmi.pins[13]);
    queue_error = 0;
    struct nv_rs_drm_commit second = state, third = state;
    /* A staged DP++ sibling must not replace the checked HDMI route. */
    nv.connectors[1].pending_info = nv.connectors[0].info;
    nv.connectors[1].has_pending_route = true;
    assert(!nv_rs_drm_commit_checked(&drm, &state.base, true));
    assert(state.hdmi_pins == 0x2000U && nv.connectors[1].has_pending_route);
    nv.connectors[1].has_pending_route = false;
    assert(!nv_rs_drm_commit_checked(&drm, &second.base, true));
    assert(dev.hdmi.pins[13] == 2 && check_calls == 4);
    /* A routine reprobe of the same EDID cannot stall the next flip. */
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, true, mock_connected_mask, 0, NULL));
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, false, 0, 0, NULL));
    assert(sink_calls == 11 && dev.hdmi.pins[13] == 2);
    edid_error = 1;
    assert(sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len) == -ENODATA);
    edid_error = 0;
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    mock_connected_mask = 0;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(sink_calls == 11 && dev.hdmi_link[13].max_tmds_mhz == 600);
    assert(nv_rs_drm_commit_checked(&drm, &third.base, true) == -EBUSY);
    assert(queue_calls == 3 && dev.hdmi.pins[13] == 2);
    /* Forced detect may change signal type before either tail runs. */
    nv.connectors[1].info.type = NV_RS_KMS_CONN_DP;
    assert(state.base.crtc[1].route_info.type == NV_RS_KMS_CONN_HDMI);
    nv_rs_drm_release_hdmi(&drm, &state.base);
    assert(sink_calls == 11 && dev.hdmi.pins[13] == 1);
    /* The failed request was checked as HDMI. Retrying as DP needs a
     * fresh check, while the other HDMI commit keeps its original pin. */
    assert(nv_rs_drm_commit_checked(&drm, &third.base, true) == -EBUSY);
    assert(queue_calls == 3 && dev.hdmi.pins[13] == 1);
    third.base.crtc[1].route_info = nv.connectors[1].info;
    assert(!nv_rs_drm_commit_checked(&drm, &third.base, true));
    nv.connectors[1].info.type = NV_RS_KMS_CONN_HDMI;
    nv_rs_drm_release_hdmi(&drm, &third.base);
    assert(sink_calls == 11 && dev.hdmi.pins[13] == 1);
    wake_failed = true;
    nv_rs_drm_release_hdmi(&drm, &second.base);
    wake_failed = false;
    assert(sink_calls == 12 && !dev.hdmi.pins[13] && !sink_caps);
    assert(!dev.hdmi_link[13].max_tmds_mhz);
    /* The latest completed probe retired that HDMI display. A submitter
     * that sampled the old DRM type may not pin it or swap state. */
    assert(nv_rs_drm_commit_checked(&drm, &state.base, true) == -EBUSY);
    assert(!dev.hdmi.pins[13] && !state.captured);
    state.base.async_update = true;
    assert(!nv_rs_drm_commit_checked(&drm, &state.base, true) && !dev.hdmi.pins[13]);
    state.base.async_update = false;
    state.base.crtc[1].base.active = false;
    assert(!nv_rs_drm_commit_checked(&drm, &state.base, true) && !dev.hdmi.pins[13]);
    assert(check_calls == 4); /* DP-only commits and asynchronous cursor updates do not pin. */
    /* A late tail after device removal must not call KMS. */
    nv.kms_dev = NULL;
    state.hdmi_pins = 0x2000U;
    nv_rs_drm_release_hdmi(&drm, &state.base);
    assert(!readers && !state.hdmi_pins);
    nv.kms_dev = &dev;
    /* A raw read cannot override DRM or reinstate a failed sample. */
    u64 generation;
    mock_connected_mask = 0x2000U;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(!kms_drm_get_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len, &generation));
    assert(sink_calls == 12);
    assert(kms_set_hdmi_edid(&dev, mock_connected_mask, edid, len, generation));
    assert(sink_calls == 13 && dev.hdmi_link[13].max_tmds_mhz == 600);
    assert(!kms_drm_get_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len, &generation));
    assert(kms_set_hdmi_edid(&dev, mock_connected_mask, NULL, 0, generation));
    assert(sink_calls == 14 && !dev.hdmi_link[13].max_tmds_mhz);
    assert(!kms_get_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(sink_calls == 14 && !dev.hdmi_link[13].max_tmds_mhz);

    /* Discovery sees the new 600 MHz sink as soon as DRM accepts it.
     * The queued flip still owns the conservative programming budget. */
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, true, 0, 0, NULL));
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(!kms_set_hdmi_edid(&dev, mock_connected_mask, NULL, 0, generation));
    assert(dev.hdmi_edid_link[13].max_tmds_mhz == 600);
    assert(sink_calls == 14 && !dev.hdmi_link[13].max_tmds_mhz);
    assert(kms_hold_hdmi(&dev, mock_connected_mask, true, 0, 0, NULL) == -EBUSY);
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, false, 0, 0, NULL));
    assert(sink_calls == 15 && dev.hdmi_link[13].max_tmds_mhz == 600);

    /* A new HDMI monitor can appear at the same ID while DRM selects
     * the override. Neither that sample nor its error may reach RM. */
    assert(!kms_drm_get_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len, &generation));
    mock_connected_mask = 0;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(!dev.hdmi_link[13].max_tmds_mhz && !sink_caps);
    mock_connected_mask = 0x2000U;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    u32 calls_on_reconnect = sink_calls;
    assert(!kms_set_hdmi_edid(&dev, mock_connected_mask, edid, len, generation));
    assert(sink_calls == calls_on_reconnect && !dev.hdmi_link[13].max_tmds_mhz);
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(!kms_set_hdmi_edid(&dev, mock_connected_mask, NULL, 0, generation));
    assert(sink_calls == calls_on_reconnect + 1 && dev.hdmi_link[13].max_tmds_mhz == 600);

    /* A file-local NVKMS query cannot retire a scanout record. Nor
     * does a transient GET_CONNECTOR failure prove a change of type. */
    tmds_5mhz = 80;
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(dev.hdmi_link[13].max_tmds_mhz == 400 && sink_caps == 5);
    tmds_5mhz = 120;
    u32 before_query = sink_calls;
    mock_connected_mask = 0;
    assert(!kms_query_connectors(&dev, conns, 4, &count));
    assert(!conns[0].connected && dev.hdmi.connected == mock_supported_mask);
    mock_connected_mask = mock_supported_mask;
    mock_connector = NV_RS_KMS_CONN_DP;
    fail_classification = true;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(conns[0].type == NV_RS_KMS_CONN_HDMI && sink_calls == before_query);
    fail_classification = false;
    mock_connector = NV_RS_KMS_CONN_HDMI;

    /* A rejected SET leaves the display's 600 MHz timing available
     * for a real commit to retry. Raw NVKMS queries are observational. */
    sink_error = 0x55U;
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(!dev.hdmi_link[13].max_tmds_mhz);
    sink_error = 0;
    assert(!kms_query_connectors(&dev, conns, 4, &count));
    assert(sink_calls == before_query + 1 && dev.hdmi_edid_link[13].max_tmds_mhz == 600);
    /* A page flip on the conservative link cannot retry the SET. A
     * success here could change the wire format during preflight. */
    struct nv_rs_drm_commit flip = {{.base = checked}};
    assert(!nv_rs_drm_commit_checked(&drm, &flip.base, true));
    assert(sink_calls == before_query + 1 && dev.hdmi.pins[13] == 1);
    nv_rs_drm_release_hdmi(&drm, &flip.base);
    assert(!dev.hdmi.pins[13] && !dev.hdmi_link[13].max_tmds_mhz);
    struct nv_rs_drm_commit retry = {{.base = flip.base, .hdmi_retry = mock_connected_mask}};
    assert(!nv_rs_drm_commit_checked(&drm, &retry.base, false));
    assert(sink_calls == before_query + 2 && sink_caps == 5 && dev.hdmi_link[13].max_tmds_mhz == 600);
    nv_rs_drm_release_hdmi(&drm, &retry.base);

    /* Do not replace the record of an in-flight commit on a second
     * acquisition. Retry once when the next unpinned request arrives. */
    tmds_5mhz = 100;
    sink_error = 0x55U;
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, true, mock_connected_mask, 0, NULL));
    assert(sink_calls == before_query + 4 && !dev.hdmi_link[13].max_tmds_mhz);
    sink_error = 0;
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, true, mock_connected_mask, 0, NULL));
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, false, 0, 0, NULL));
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, false, 0, 0, NULL));
    assert(sink_calls == before_query + 4);
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(sink_calls == before_query + 5 && sink_caps == 5 && dev.hdmi_link[13].max_tmds_mhz == 500);
    tmds_5mhz = 120;

    /* A coalesced HPD event can interrupt firmware EDID selection
     * without a single disconnected GET_CONNECT_STATE sample. */
    assert(!kms_drm_get_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len, &generation));
    refreshed = 0;
    kms_hotplug_irq_trampoline((unsigned long)&dev, mock_connected_mask, 0);
    assert(!refreshed); /* A known HDMI-only connector must not trigger DP AUX. */
    assert(!dev.dp_unplug_seq[13]);
    assert(!kms_set_hdmi_edid(&dev, mock_connected_mask, edid, len, generation));
    assert(!sink_caps && !dev.hdmi_link[13].max_tmds_mhz);
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));

    /* A replacement can reuse both the HDMI port and the SOR and
     * still accept the old timing. No earlier pin need be in flight. */
    struct nv_rs_drm_commit changed = {{.base = flip.base}};
    changed.hdmi_checked = mock_connected_mask;
    changed.hdmi_route[13] = kms_hdmi_route(&dev, mock_connected_mask);
    u32 submitted = queue_calls, validated = check_calls;
    assert(!dev.hdmi.pins[13] && !check_error && !queue_error);
    kms_hotplug_irq_trampoline((unsigned long)&dev, mock_connected_mask, 0);
    assert(nv_rs_drm_commit_checked(&drm, &changed.base, true) == -EBUSY);
    assert(!changed.captured && !changed.hdmi_pins && !readers && !dev.hdmi.pins[13]);
    assert(queue_calls == submitted && check_calls == validated);
    assert(!dev.hdmi_link[13].max_tmds_mhz);
    /* A probe may have consumed the HPD, read the same EDID and even
     * recovered the old budget before the first hold. A stale modeset
     * cannot retry a failed SET on behalf of the replacement, either. */
    changed.hdmi_retry = mock_connected_mask;
    for (unsigned refused = 0; refused <= 1; ++refused) {{
        changed.hdmi_route[13] = kms_hdmi_route(&dev, mock_connected_mask);
        kms_hotplug_irq_trampoline((unsigned long)&dev, mock_connected_mask, mock_connected_mask);
        assert(dev.dp_unplug_seq[13] == (int)refused + 1);
        sink_error = refused ? 0x55U : 0;
        assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
        sink_error = 0;
        assert(!kms_hdmi_hpd_pending(&dev, mock_connected_mask));
        assert(dev.hdmi_link[13].max_tmds_mhz == (refused ? 0 : 600));
        assert(dev.hdmi.retry == (refused ? mock_connected_mask : 0));
        u32 published = sink_calls;
        assert(nv_rs_drm_commit_checked(&drm, &changed.base, false) == -EBUSY);
        assert(!changed.captured && !changed.hdmi_pins && !readers && !dev.hdmi.pins[13]);
        assert(sink_calls == published && queue_calls == submitted && check_calls == validated);
    }}
    /* The failed SET above is now eligible for retry. An IRQ while it
     * sleeps must reject the commit before the final check or swap. */
    changed.hdmi_route[13] = kms_hdmi_route(&dev, mock_connected_mask);
    hpd_during_set = mock_connected_mask;
    assert(nv_rs_drm_commit_checked(&drm, &changed.base, false) == -EBUSY);
    assert(!hpd_during_set && !changed.captured && !changed.hdmi_pins && !readers);
    assert(!dev.hdmi.pins[13] && queue_calls == submitted && check_calls == validated);
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    changed.hdmi_retry = 0;

    /* An IRQ at acquisition rolls back only this commit's reference. */
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, true, 0, 0, NULL));
    changed.hdmi_route[13] = kms_hdmi_route(&dev, mock_connected_mask);
    hpd_during_hold = mock_connected_mask;
    assert(nv_rs_drm_commit_checked(&drm, &changed.base, true) == -EBUSY);
    assert(!hpd_during_hold && !changed.captured && !changed.hdmi_pins && !readers);
    assert(dev.hdmi.pins[13] == 1 && queue_calls == submitted && check_calls == validated);
    assert(!kms_hold_hdmi(&dev, mock_connected_mask, false, 0, 0, NULL));
    assert(!dev.hdmi.pins[13]);
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));

    /* A fresh validation survives unrelated HPD and ordinary reads. */
    changed.hdmi_route[13] = kms_hdmi_route(&dev, mock_connected_mask);
    kms_hotplug_irq_trampoline((unsigned long)&dev, BIT(1), 0);
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    hpd_during_hold = BIT(1);
    assert(!nv_rs_drm_commit_checked(&drm, &changed.base, true));
    assert(!hpd_during_hold && queue_calls == submitted + 1 && check_calls == validated + 1);
    nv_rs_drm_release_hdmi(&drm, &changed.base);
    assert(!dev.hdmi.pins[13] && !readers);
    assert(!sample_drm_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));

    /* Never program the old sink's link on a reused ID. The queued tail
     * must check before touching hardware, then release the old hold. */
    struct nv_rs_kms_head_commit queued = {{
        .head = 0, .dpy_id = mock_connected_mask, .enable = true,
        .connector_type = NV_RS_KMS_CONN_HDMI
    }};
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, true, queued.dpy_id, 0, NULL));
    /* The DP refresh sees only plugged DP IDs. HDMI sees both masks. */
    dev.dp_dpy_mask = BIT(1) | BIT(2);
    refreshed = 0;
    kms_hotplug_irq_trampoline((unsigned long)&dev, BIT(1), BIT(2));
    assert(refreshed == BIT(1));
    assert(!dev.dp_unplug_seq[1] && dev.dp_unplug_seq[2] == 1);
    assert(!kms_commit_head(&dev, &queued) && hw_calls == 1);
    refreshed = 0;
    kms_hotplug_irq_trampoline((unsigned long)&dev, 0, queued.dpy_id);
    assert(!refreshed);
    assert(dev.dp_unplug_seq[13] == 3 && dev.dp_unplug_seq[2] == 1);
    /* A rejected flip must retire pending audio cleanup on a detached
     * head without disturbing the audio on an active one. */
    dev.heads[0].hw_audio_cleanup_mask = 1U;
    dev.heads[1].hw_audio_active = true;
    dev.heads[1].hw_audio_cleanup_mask = 1U;
    assert(kms_commit_head(&dev, &queued) == -ESTALE && hw_calls == 1);
    assert(!dev.heads[0].hw_audio_cleanup_mask);
    assert(dev.heads[1].hw_audio_active && dev.heads[1].hw_audio_cleanup_mask == 1U);
    dev.heads[1].hw_audio_active = false;
    dev.heads[1].hw_audio_cleanup_mask = 0U;
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, false, 0, 0, NULL));
    assert(!sample_drm_edid(&dev, queued.dpy_id, edid, sizeof(edid), &len));
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, true, queued.dpy_id, 0, NULL));
    mock_connected_mask = 0;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    mock_connected_mask = mock_supported_mask;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(!sample_drm_edid(&dev, queued.dpy_id, edid, sizeof(edid), &len));
    assert(kms_commit_head(&dev, &queued) == -ESTALE && hw_calls == 1);
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, false, 0, 0, NULL));
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, true, queued.dpy_id, 0, NULL));
    assert(!kms_commit_head(&dev, &queued) && hw_calls == 2);
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, false, 0, 0, NULL));

    /* A different DRM sample on the same connection must wait for
     * the submitted flips. It cannot revoke either of their holds. */
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, true, queued.dpy_id, 0, NULL));
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, true, queued.dpy_id, 0, NULL));
    assert(!kms_drm_get_edid(&dev, queued.dpy_id, edid, sizeof(edid), &len, &generation));
    assert(kms_set_hdmi_edid(&dev, queued.dpy_id, NULL, 0, generation));
    assert(kms_hold_hdmi(&dev, queued.dpy_id, true, queued.dpy_id, 0, NULL) == -EBUSY);
    assert(!kms_commit_head(&dev, &queued) && hw_calls == 3);
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, false, 0, 0, NULL));
    assert(sink_caps == 5 && dev.hdmi_link[13].max_tmds_mhz == 600);
    assert(!kms_commit_head(&dev, &queued) && hw_calls == 4);
    assert(!kms_hold_hdmi(&dev, queued.dpy_id, false, 0, 0, NULL));
    assert(!sink_caps && !dev.hdmi_link[13].max_tmds_mhz);
    assert(!sample_drm_edid(&dev, queued.dpy_id, edid, sizeof(edid), &len));

    /* A rejected HDMI clear must never authorize the raw NVKMS EDID
     * path on a slot that has since been reclassified as DisplayPort. */
    assert(sink_caps == 5 && dev.hdmi_link[13].max_tmds_mhz == 600);
    sink_error = 0x56;
    mock_connector = NV_RS_KMS_CONN_DP;
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(!sink_caps && !dev.hdmi_link[13].max_tmds_mhz);
    sink_error = 0;
    u32 before_read = sink_calls;
    assert(!kms_get_edid(&dev, mock_connected_mask, edid, sizeof(edid), &len));
    assert(len && !sink_caps && !dev.hdmi_link[13].max_tmds_mhz);
    assert(!kms_drm_query_connectors(&dev, conns, 4, &count));
    assert(sink_calls == before_read + 1 && !sink_caps);

    /* 1. Disconnect retires absent-sink and sleep bits while preserving source-side GPU FEC. */
    kms_dp_mark_dsc_cleanup(&dev, 0x2000U, 0x2000U, 0x2000U);
    dev.dsc_teardown_sleep_mask = 0x2000U;
    mock_connected_mask = 0x0000U;
    mock_interleave_arm_cleanup = false;
    assert(kms_drm_query_connectors(&dev, conns, 4U, &count) == 0 && count == 1U);
    assert(dev.dsc_teardown_sink_mask == 0U && dev.dsc_teardown_fec_ready_mask == 0U);
    assert(!dev.dsc_teardown_sleep_mask);
    assert(dev.dsc_teardown_fec_mask == 0x2000U && kms_dp_pending_dsc_mask(&dev) == 0x2000U);
    assert(dev.dsc_disconnected_mask == 0x2000U);

    /* 2. Concurrent DSC cleanup armed AFTER probe_gen snapshot (during GET_CONNECT_STATE) must survive! */
    mock_connected_mask = 0x0000U;
    mock_interleave_arm_cleanup = true;
    assert(kms_drm_query_connectors(&dev, conns, 4U, &count) == 0 && count == 1U);
    assert(dev.dsc_teardown_sink_mask == 0x2000U);
    assert(dev.dsc_teardown_fec_ready_mask == 0x2000U);
    assert(dev.dsc_teardown_fec_mask == 0x2000U);

    /* 3. Next non-interleaved disconnect probe retires sink + fec_ready while keeping GPU FEC bit. */
    mock_interleave_arm_cleanup = false;
    assert(kms_drm_query_connectors(&dev, conns, 4U, &count) == 0 && count == 1U);
    assert(dev.dsc_teardown_sink_mask == 0U && dev.dsc_teardown_fec_ready_mask == 0U);
    assert(dev.dsc_teardown_fec_mask == 0x2000U && dev.dsc_disconnected_mask == 0x2000U);

    /* 3b. Displays but no display channels (#2301): no connector, real or virtual. */
    dev.hw_channels_ready = false;
    dev.has_physical_connectors = dev.connector_probe_ok = false;
    mock_connected_mask = 0x2000U;
    count = 9U;
    assert(kms_query_connectors(&dev, conns, 4U, &count) == 0 && count == 0U);
    assert(dev.has_physical_connectors && dev.connector_probe_ok);
    mock_supported_mask = 0U; /* a GPU without displays keeps its virtual connector */
    assert(kms_query_connectors(&dev, conns, 4U, &count) == 0 && count == 1U && conns[0].connected);
    assert(!dev.has_physical_connectors);
    mock_supported_mask = 0x2000U;
    mock_connected_mask = 0U;
    dev.hw_channels_ready = true;

    /* 4. Minor C3Z5C + C4INL (reversed completion attempt with deterministic contention proof):
     * Thread A holds conn_probe_lock and pauses inside GET_CONNECT_STATE (disconnected=0x0000);
     * Thread B enters concurrently and visibly blocks on conn_probe_lock (conn_probe_waiters >= 1)
     * BEFORE Thread A is released, proving serialization under contention! */
    pthread_t ta, tb;
    tracked_probe_lock = &dev.conn_probe_lock;
    bar_mode = 1; first_paused = false; allow_first = false; conn_sample_seq = 0U;
    conn_probe_waiters = 0U;
    first_sample_val = 0x0000U; second_sample_val = 0x2000U;
    assert(pthread_create(&ta, NULL, probe_thread_fn, &dev) == 0);
    pthread_mutex_lock(&bar_mtx);
    while (!first_paused)
        pthread_cond_wait(&bar_cv, &bar_mtx);
    pthread_mutex_unlock(&bar_mtx);
    assert(pthread_create(&tb, NULL, probe_thread_fn, &dev) == 0);
    {{
        struct timespec dl;
        clock_gettime(CLOCK_REALTIME, &dl);
        dl.tv_sec += 2;
        pthread_mutex_lock(&bar_mtx);
        while (conn_probe_waiters == 0U) {{
            int wr = pthread_cond_timedwait(&bar_cv, &bar_mtx, &dl);
            assert(wr == 0 || conn_probe_waiters > 0U);
        }}
        assert(conn_probe_waiters >= 1U && conn_sample_seq == 1U);
        allow_first = true;
        pthread_cond_broadcast(&bar_cv);
        pthread_mutex_unlock(&bar_mtx);
    }}
    assert(pthread_join(ta, NULL) == 0 && pthread_join(tb, NULL) == 0);
    assert(conn_sample_seq == 2U && dev.dsc_disconnected_mask == 0U);
    tracked_probe_lock = NULL;

    /* 5. Minor C3Z5C (reversed sample order): Thread A enters kms_query_connectors FIRST and pauses
     * BEFORE conn_probe_lock (after GET_SUPPORTED); Thread B runs to completion and samples connected (0x2000);
     * monitor unplugs before A enters RM -> A samples disconnected (0x0000) and MUST publish the newer RM sample! */
    bar_mode = 2; first_paused = false; allow_first = false; conn_sample_seq = 0U;
    first_sample_val = 0x2000U; second_sample_val = 0x0000U;
    assert(pthread_create(&ta, NULL, probe_thread_fn, &dev) == 0);
    pthread_mutex_lock(&bar_mtx);
    while (!first_paused)
        pthread_cond_wait(&bar_cv, &bar_mtx);
    pthread_mutex_unlock(&bar_mtx);
    assert(pthread_create(&tb, NULL, probe_thread_fn, &dev) == 0);
    assert(pthread_join(tb, NULL) == 0);
    assert(conn_sample_seq == 1U && dev.dsc_disconnected_mask == 0U); /* B sampled connected first */
    pthread_mutex_lock(&bar_mtx);
    allow_first = true;
    pthread_cond_broadcast(&bar_cv);
    pthread_mutex_unlock(&bar_mtx);
    assert(pthread_join(ta, NULL) == 0);
    assert(conn_sample_seq == 2U && dev.dsc_disconnected_mask == 0x2000U); /* A's newer RM disconnect wins! */
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "disconnect_gen_probe"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-pthread",
                 f"-I{MODESET_SOURCE.parent}", "-x", "c", "-", "-x", "none",
                 hdmi_lib(tmp), "-ldl", "-lm", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "disconnect_probe_generation_guards_new_dsc_cleanup", cwd=tmp)

    def test_open_device_waits_for_final_close_dsc_teardown(self):
        source = MODESET_SOURCE.read_text()
        retain_block = extract_block(
            source,
            "#define NV_RS_KMS_MAX_RETAINED_DSC 32U",
            "nv_rs_retained_dsc_cleanups[NV_RS_KMS_MAX_RETAINED_DSC];",
        )
        retain_masks_fn = extract_function(source, "static void kms_dp_retain_masks_locked(")
        retain_fn = extract_function(source, "static void kms_dp_retain_pending_cleanups(")
        has_retiring_locked_fn = extract_function(source, "static bool kms_has_retiring_session_locked(")
        has_retiring_fn = extract_function(source, "static bool kms_has_retiring_session(")
        has_unquiesced_fn = extract_function(source, "static bool kms_has_unquiesced_retained_session_locked(")
        adopt_fn = extract_function(source, "static void kms_dp_adopt_retained_cleanups_locked(")
        has_closing_fn = extract_function(source, "static bool kms_has_closing_device(")
        open_fn = extract_function(source, "static int kms_open_device(")
        close_fn = close_device(source)
        perm_has_dpy_fn = extract_function(source, "static bool nv_rs_modeset_perm_has_dpy_locked(")
        set_dpy_attr_fn = extract_function(source, "static long nv_rs_modeset_set_dpy_attribute(")
        # the removal table and the in-creation mark kms_open_device consults (nv_rs_ms_cb_remove sets them), up to
        # kms_gpu_removing_locked: kms_dev_removing_locked after it has no caller here (-Wunused-function)
        removal_state = extract_block(
            source,
            "static u32 nv_rs_kms_removing_gpus[NV_RS_KMS_MAX_GPUS];",
            "static bool kms_dev_removing_locked(",
        ).removesuffix("static bool kms_dev_removing_locked(")
        harness = f"""
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;

#define __iomem
#define __user
#define U64_MAX (~0ULL)
#define pr_warn(...) ((void)0)
#define GFP_KERNEL 0
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_KMS_H_DEVICE 0x00080001U
#define NV_KMS_H_NVDISPLAY 0x00080004U
#define NV_UDISP_NVDISP_CORE_BASE 0x680000ULL

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD(name) struct list_head name = {{ &(name), &(name) }}
static inline bool list_empty(const struct list_head *l) {{ return l->next == l; }}
static inline void INIT_LIST_HEAD(struct list_head *l) {{ l->next = l; l->prev = l; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    struct list_head *p = h->prev;
    n->next = h; n->prev = p; p->next = n; h->prev = n;
}}
static inline void list_del_init(struct list_head *e) {{
    if (e->next && e->prev) {{ e->next->prev = e->prev; e->prev->next = e->next; }}
    INIT_LIST_HEAD(e);
}}
static inline void list_del(struct list_head *e) {{ list_del_init(e); }}
#define container_of_var(ptr, var, member) ((typeof(var))((char *)(ptr) - ((char *)&(var)->member - (char *)(var))))
#define list_for_each_entry(pos, head, member) \\
    for (pos = (typeof(pos))((char *)((head)->next) - ((char *)&((typeof(pos))0)->member - (char *)0)); \\
         &pos->member != (head); \\
         pos = (typeof(pos))((char *)(pos->member.next) - ((char *)&((typeof(pos))0)->member - (char *)0)))
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = (typeof(pos))((char *)((head)->next) - ((char *)&((typeof(pos))0)->member - (char *)0)), \\
         n = (typeof(pos))((char *)(pos->member.next) - ((char *)&((typeof(pos))0)->member - (char *)0)); \\
         &pos->member != (head); \\
         pos = n, n = (typeof(pos))((char *)(pos->member.next) - ((char *)&((typeof(pos))0)->member - (char *)0)))

#define ARRAY_SIZE(x) (sizeof(x) / sizeof((x)[0]))
typedef pthread_mutex_t mutex_t;
typedef pthread_mutex_t spinlock_t;
typedef struct {{ pthread_mutex_t m; pthread_cond_t c; }} wq_t;
#define mutex_lock(m) pthread_mutex_lock(m)
#define mutex_unlock(m) pthread_mutex_unlock(m)
#define mutex_init(m) pthread_mutex_init(m, NULL)
#define mutex_destroy(m) pthread_mutex_destroy(m)
#define ida_init(i) ((void)(i))
#define ida_destroy(i) ((void)(i))
#define spin_lock_init(l) pthread_mutex_init(l, NULL)
#define spin_lock_irqsave(l, f) do {{ (void)(f); pthread_mutex_lock(l); }} while (0)
#define spin_unlock_irqrestore(l, f) do {{ (void)(f); pthread_mutex_unlock(l); }} while (0)
static bool open_wait_entered = false;
static bool mock_teardown_return = true;
#define wait_event(wq, cond) do {{ \\
    pthread_mutex_lock(&(wq).m); \\
    while (!(cond)) {{ \\
        open_wait_entered = true; \\
        pthread_cond_broadcast(&(wq).c); \\
        pthread_cond_wait(&(wq).c, &(wq).m); \\
    }} \\
    pthread_mutex_unlock(&(wq).m); \\
}} while (0)
#define wake_up_all(wq) do {{ \\
    pthread_mutex_lock(&(wq)->m); \\
    pthread_cond_broadcast(&(wq)->c); \\
    pthread_mutex_unlock(&(wq)->m); \\
}} while (0)

struct nv_rs_kms_mem_entry {{ struct list_head link; }};
struct nv_rs_modeset_dma_buf {{ void *cpu_va; void *os_handle; }};
struct nv_rs_kms_retained_session {{
    struct list_head link;
    struct list_head retiring_link;
    bool retiring;
    u64 seq;
    u32 gpu_id;
    u64 dma_session_id;
    u32 h_client;
    u32 unquiesced_sink_mask;
    u32 unquiesced_fec_mask;
    u32 unquiesced_fec_ready_mask;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    struct list_head retained_mem_list;
}};
struct nv_rs_kms_gpu_caps {{
    u32 gpu_id, max_heads, max_sors, max_windows, generic_page_kind, page_kind_generation, sector_layout;
    u32 core_channel_class, window_channel_class, cursor_channel_class, disp_class;
    u8 display_present;
    u64 bar0_phys, bar0_size;
}};
struct nv_rs_kms_head_state {{
    struct nv_rs_kms_device *dev;
    u32 head;
    int vblank_enabled, vblank_waiters_count, hw_vblank_seq, vblank_irq_slot;
    bool vblank_irq_armed;
    u32 vblank_seq;
    u64 virt_vblank_seq, sem_hw_seq;
    spinlock_t vblank_work_lock;
    mutex_t vblank_deliver_lock;
    int vblank_work;
    struct list_head vblank_waiters;
    bool hw_active, hw_detach_pending, hw_disable_cleanup_pending, hw_dsc_enabled, crc_notifier_ready, crc_stop_pending;
    u32 hw_dpy_id, hw_pending_cleanup_dpy_mask, crc_notifier_ctxdma;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
}};
struct nv_rs_kms_device {{
    struct list_head link;
    struct list_head closing_link;
    u32 refcount, gpu_id, h_client, num_heads;
    u64 dma_session_id;
    bool rm_open, rm_open_lendable, hw_channels_ready, is_placeholder, removing;
    struct nv_rs_kms_gpu_caps caps;
{CLOSE_CHANNEL_FIELDS}
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask, dsc_teardown_sleep_mask;
    u32 dsc_disconnected_mask;
    u32 dp_dpy_mask;
    u32 edp_dpy_mask;
    u64 dsc_teardown_gen;
    mutex_t conn_probe_lock;
    int hdmi_changed;
    struct nv_rs_kms_retained_session *session_retention;
    int hotplug_irq_slot, hotplug_work;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list;
    int fb_slot_ida;
    mutex_t scanout_bind_lock, commit_lock, dp_aux_lock[32];
    spinlock_t retained_mem_lock;
    struct list_head retained_mem_list;
    struct list_head bar1_put_link;
    bool bar1_quiesced;
    struct list_head vblank_sem_list;
}};

static mutex_t nv_rs_kms_open_lock = PTHREAD_MUTEX_INITIALIZER;
static mutex_t nv_rs_kms_lock = PTHREAD_MUTEX_INITIALIZER;
static spinlock_t nv_rs_kms_closing_lock = PTHREAD_MUTEX_INITIALIZER;
static LIST_HEAD(nv_rs_kms_devices);
static LIST_HEAD(nv_rs_kms_closing_devices);
static LIST_HEAD(nv_rs_retained_session_list);
static LIST_HEAD(nv_rs_kms_retiring_sessions);
static wq_t nv_rs_kms_close_wq = {{ PTHREAD_MUTEX_INITIALIZER, PTHREAD_COND_INITIALIZER }};
static atomic_uint_fast64_t nv_rs_retire_seq_gen = 0;
static int virtual_heads = 2;
#define NV_RS_KMS_MAX_GPUS 32U
#define lockdep_assert_held(l) ((void)(l))
{removal_state}

static void *kzalloc(size_t sz, int gfp) {{ (void)gfp; return calloc(1, sz); }}
static void kfree(void *p) {{ free(p); }}
static void atomic_set(int *v, int x) {{ *v = x; }}
static void atomic64_set(int *v, int x) {{ *v = x; }}
static u64 atomic64_inc_return(atomic_uint_fast64_t *v) {{ return (u64)atomic_fetch_add(v, 1) + 1ULL; }}
#define INIT_DELAYED_WORK(w, fn) ((void)(w), (void)(fn))
#define kms_virtual_timer_init(hs) ((void)(hs))
#define kms_vblank_work_fn NULL
#define INIT_WORK(w, fn) ((void)(w), (void)(fn))
#define kms_hotplug_work_fn NULL
#define kms_hotplug_irq_trampoline NULL
#define kms_vblank_irq_trampoline NULL
static bool rm_open_fails;
static u32 maps, unmaps;
static char bar0_window;
static void *ioremap(u64 a, unsigned long s) {{ (void)a; (void)s; ++maps; return &bar0_window; }}
static void iounmap(void *p) {{ assert(p == &bar0_window); ++unmaps; }}
static int nv_rs_modeset_query_gpu_caps(u32 g, struct nv_rs_kms_gpu_caps *c) {{
    (void)g;
    memset(c, 0, sizeof(*c));
    c->max_heads = 2;
    if (rm_open_fails) {{
        c->display_present = 1;
        c->bar0_phys = c->bar0_size = 0x1000000U;
    }}
    return 0;
}}
static int nv_rs_modeset_open_gpu(u32 g, void *p) {{ (void)g; (void)p; return rm_open_fails ? -EAGAIN : 0; }}
static bool probe_channels;
static u32 fail_head, irq_calls, gpu_closes, client_frees, dma_frees;
static u32 detached_windows, freed_windows, core_frees;
static void nv_rs_modeset_close_gpu(u32 g, void *p) {{
    (void)g; (void)p;
    if (probe_channels)
        ++gpu_closes;
}}
static bool mock_init_rm_ok = true;
static void kms_init_rm_display_session(struct nv_rs_kms_device *d) {{
    mutex_lock(&nv_rs_kms_lock);
    assert(nv_rs_kms_creating && nv_rs_kms_creating_gpu == d->gpu_id);
    mutex_unlock(&nv_rs_kms_lock);
    if (mock_init_rm_ok)
        d->h_client = 0xc1d00001U;
    if (!probe_channels)
        return;
    d->caps.core_channel_class = 0xc67dU;
    d->caps.window_channel_class = 0xc67eU;
    d->num_heads = NV_RS_KMS_MAX_HEADS;
    d->core_ch_ready = d->rm_disp_ready = d->hw_channels_ready = true;
    d->core_pb.os_handle = &d->core_pb;
    for (u32 h = 0; h < d->num_heads; ++h) {{
        d->win_pb[h].os_handle = &d->win_pb[h];
        if (h == fail_head)
            break; /* RM allocation failed with this push buffer already registered. */
        d->win_ready[h] = true;
    }}
}}
static int nv_rs_modeset_register_irq_callback(int t, u32 g, u32 h, int z, unsigned long f, unsigned long a, bool *armed) {{ (void)t;(void)g;(void)z;(void)f;(void)a;
    if (probe_channels)
        ++irq_calls;
    if (armed)
        *armed = h == 1U;
    return -1;
}}
static void nv_rs_modeset_unregister_irq_callback(u32 s) {{ (void)s; }}
static void cancel_delayed_work_sync(int *w) {{ (void)w; }}
static void cancel_work_sync(int *w) {{ (void)w; }}
#define kms_virtual_timer_fini(hs) ((void)(hs))
static void kms_cancel_vblank_waiters(struct nv_rs_kms_device *d, void *f, u32 h, bool a) {{ (void)d;(void)f;(void)h;(void)a; }}
static bool kms_bar1_quiesce_active_locked(u32 gpu_id) {{ (void)gpu_id; return false; }}
static void kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {{ (void)d;(void)e; }}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{
    if (probe_channels) {{
        assert(b->os_handle && client_frees);
        ++dma_frees;
    }}
    b->os_handle = NULL;
}}
static int mock_pwr_set_rc = 0;
static u32 pwr_set_calls = 0U;
static u32 pwr_set_last_dpy = 0U;
static bool pwr_set_last_on = false;
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 dpy, bool on) {{
    (void)d;
    pwr_set_calls++;
    pwr_set_last_dpy = dpy;
    pwr_set_last_on = on;
    return mock_pwr_set_rc;
}}
static mutex_t nv_rs_modeset_owner_lock = PTHREAD_MUTEX_INITIALIZER;
struct nv_rs_kms_ioctl_params {{ u64 address; u32 size; }};
struct nv_rs_nvkms_attr_valid_values {{ u32 flags; s64 min_or_mask; s64 max_val; }};
struct nv_rs_kms_device_slot {{ u32 gpu_id, rm_device_id, num_disps, num_heads; struct nv_rs_kms_device *kms_dev; }};
struct nv_rs_modeset_file {{ mutex_t lock; bool is_owner; u32 perm_head_mask; u32 perm_dpy_mask; struct nv_rs_kms_device_slot slot; }};
static unsigned long copy_from_user(void *dst, const void *src, unsigned long n) {{ memcpy(dst, src, n); return 0UL; }}
static unsigned long copy_to_user(void *dst, const void *src, unsigned long n) {{ memcpy(dst, src, n); return 0UL; }}
static void nv_rs_kms_client_dpy_attr(struct nv_rs_modeset_file *f, u32 *h, u32 *attr) {{ (void)f;(void)h;(void)attr; }}
static int nv_rs_nvkms_validate_set_dpy_attribute(u64 a, u32 s, u32 d, u32 h, u32 dpy) {{ (void)a;(void)s;(void)d;(void)h;(void)dpy; return 0; }}
static bool nv_rs_modeset_find_conn_type(struct nv_rs_modeset_file *f, u32 d, u32 h, u32 dpy, u32 *rm, u32 *ct) {{ (void)f;(void)d;(void)h;(void)dpy; if (rm) *rm = 0U; if (ct) *ct = 1U; return true; }}
static int nv_rs_nvkms_dpy_attr_valid(u32 attr, struct nv_rs_nvkms_attr_valid_values *vv) {{ (void)attr; vv->flags = 2U; vv->min_or_mask = 0; vv->max_val = 3; return 0; }}
static struct nv_rs_kms_device_slot *nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 h) {{ (void)h; return &f->slot; }}
static bool nv_rs_modeset_is_owner_locked(struct nv_rs_modeset_file *f, struct nv_rs_kms_device_slot *s) {{ (void)s; return f->is_owner; }}
static u8 nv_rs_nvkms_perm_has_head(u64 file_id, u32 r, u32 disp_idx, u32 head, u32 dpy_mask, u8 req_layers) {{
    const struct nv_rs_modeset_file *mf = (const struct nv_rs_modeset_file *)(uintptr_t)file_id;
    (void)r;
    assert(head < NV_RS_KMS_MAX_HEADS);
    if (disp_idx != 0U || req_layers != 0U) return 0U;
    if ((mf->perm_head_mask & (1U << head)) == 0U) return 0U;
    return (dpy_mask != 0U && (mf->perm_dpy_mask & dpy_mask) != 0U) ? 1U : 0U;
}}
static s64 mock_dpms;
static bool mock_attrs_full;
static int nv_rs_nvkms_dpy_attr_get(u32 r, u32 dpy, u32 attr, s64 *val) {{
    (void)r;(void)dpy; assert(attr == 29U);
    *val = mock_dpms;
    return 0;
}}
static int nv_rs_nvkms_dpy_attr_set(u32 r, u32 dpy, u32 attr, s64 val) {{
    (void)r;(void)dpy; assert(attr == 29U);
    /* As DisplayControlState::set_dpy_attr: 0, the default, needs no entry; another value takes one, if the display
     * has none yet. */
    if (mock_attrs_full && val != 0 && mock_dpms == 0) return -ENOSPC;
    mock_dpms = val;
    return 0;
}}
static u32 kms_dp_pending_dsc_mask_locked(const struct nv_rs_kms_device *d) {{ return d->dsc_teardown_sink_mask; }}
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) {{ return kms_dp_pending_dsc_mask_locked(d); }}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 s, u32 f, u32 r) {{ d->dsc_teardown_sink_mask |= s | f | r; }}
static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *h) {{ return h->hw_dsc_enabled || h->hw_detach_pending; }}
static void kms_audio_disable_head(struct nv_rs_kms_device *dev, struct nv_rs_kms_head_state *hs, bool pre_modeset) {{
    (void)dev; (void)hs; (void)pre_modeset;
}}
{KMS_HW_DETACH_HEAD_CORE_STUB}
static u32 mock_free_client_st = 0U;
static u32 mock_pause_free_client = 0U;
static bool entered_retire_free = false;
static bool allow_retire_free_finish = false;
static pthread_mutex_t sync_m = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t sync_c = PTHREAD_COND_INITIALIZER;

static u32 kms_rm_free_status(u32 r, u32 p, u32 o) {{
    (void)r; (void)p;
    if (probe_channels) {{
        if (o == r) {{
            assert(!p && core_frees);
            ++client_frees;
            return mock_free_client_st;
        }}
        assert(p == NV_KMS_H_NVDISPLAY && !client_frees);
        if (o == NV_KMS_H_CORE_CH)
            ++core_frees;
        else {{
            u32 h = o - NV_KMS_H_WIN_CH_BASE;
            assert(h < NV_RS_KMS_MAX_HEADS && (detached_windows & (1U << h)));
            assert(!(freed_windows & (1U << h)));
            freed_windows |= 1U << h;
        }}
        return o == NV_KMS_H_CORE_CH ? 0x65U : 0U;
    }}
    if (mock_pause_free_client != 0U && o == mock_pause_free_client) {{
        pthread_mutex_lock(&sync_m);
        entered_retire_free = true;
        pthread_cond_broadcast(&sync_c);
        while (!allow_retire_free_finish)
            pthread_cond_wait(&sync_c, &sync_m);
        pthread_mutex_unlock(&sync_m);
    }}
    return mock_free_client_st;
}}

static bool entered_teardown = false;
static bool allow_teardown_finish = false;
static bool teardown_finished = false;
static bool new_open_finished = false;

static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *dev, u32 dpy_id) {{
    pthread_mutex_lock(&sync_m);
    entered_teardown = true;
    pthread_cond_broadcast(&sync_c);
    while (!allow_teardown_finish)
        pthread_cond_wait(&sync_c, &sync_m);
    teardown_finished = true;
    pthread_mutex_unlock(&sync_m);
    if (!mock_teardown_return)
        return false;
    dev->dsc_teardown_sink_mask &= ~dpy_id;
    dev->dsc_teardown_fec_mask &= ~dpy_id;
    dev->dsc_teardown_fec_ready_mask &= ~dpy_id;
    return true;
}}

{retain_block}
{retain_masks_fn}
{retain_fn}
{close_dependencies(source)}
{has_retiring_locked_fn}
{has_retiring_fn}
{has_unquiesced_fn}
{adopt_fn}
{has_closing_fn}
#define nv_rs_modeset_dma_gpu_stop_confirmed(gpu) false
#define nv_rs_modeset_dma_gpu_session_stop_confirmed(gpu, sid) false
#define nv_rs_modeset_dma_gpu_current_session(gpu) 0ULL
#define nv_rs_modeset_dma_reclaim(gpu) ((void)(gpu))
{extract_function(source, "static bool kms_retained_session_stop_confirmed(")}
{extract_function(source, "static bool kms_release_stopped_retained_sessions(")}
{extract_function(source, "static void kms_map_disp_bar0(")}
{extract_function(source, "static void kms_unmap_disp_bar0(")}
#undef nv_rs_modeset_gsp_detach_pushbuf
static u32 nv_rs_modeset_gsp_detach_pushbuf(u32 gpu, u32 client, u32 cls, u32 head) {{
    assert(probe_channels && gpu == 0x10U && client == 0xc1d00001U);
    if (cls == 0xc67eU)
        detached_windows |= 1U << head;
    else
        assert(cls == 0xc67dU);
    return cls == 0xc67dU ? 0x65U : 0U;
}}
{close_fn}
{open_fn}
{perm_has_dpy_fn}
{set_dpy_attr_fn}

static void *closer_thread(void *arg) {{
    kms_close_device((struct nv_rs_kms_device *)arg);
    return NULL;
}}

struct opener_arg {{
    u32 gpu;
    struct nv_rs_kms_device *out;
    int rc;
    atomic_bool done;
}};

static void *opener_fn(void *p) {{
    struct opener_arg *a = (struct opener_arg *)p;
    a->rc = kms_open_device(a->gpu, &a->out);
    pthread_mutex_lock(&sync_m);
    assert(teardown_finished); /* New open MUST NOT complete before old DSC teardown! */
    new_open_finished = true;
    pthread_mutex_unlock(&sync_m);
    atomic_store(&a->done, true);
    return NULL;
}}

static void test_partial_window_open(void) {{
    probe_channels = true;
    for (u32 missing = 0; missing < NV_RS_KMS_MAX_HEADS; ++missing) {{
        struct nv_rs_kms_device *dev = NULL;
        fail_head = missing;
        irq_calls = gpu_closes = client_frees = dma_frees = 0;
        detached_windows = freed_windows = core_frees = 0;
        assert(kms_open_device(0x10U, &dev) == -EIO && !dev);
        assert(!nv_rs_kms_creating);
        assert(list_empty(&nv_rs_kms_devices) && list_empty(&nv_rs_kms_closing_devices));
        assert(!irq_calls && gpu_closes == 1 && client_frees == 1 && core_frees == 1);
        assert(detached_windows == (1U << missing) - 1 && freed_windows == detached_windows);
        assert(dma_frees == missing + 2); /* Core and all attempted Windows. */

        fail_head = NV_RS_KMS_MAX_HEADS;
        detached_windows = freed_windows = core_frees = client_frees = 0;
        assert(kms_open_device(0x10U, &dev) == 0 && dev && dev->win_ready[missing]);
        assert(!nv_rs_kms_creating);
        assert(irq_calls == 1 + dev->num_heads);
        /* A head whose vblank IRQ cannot be armed is recorded and does not fail the open. */
        assert(!dev->heads[0].vblank_irq_armed && dev->heads[1].vblank_irq_armed);
        channel_failures = 0;
        core_detach_info = win0_detach_debug = false;
        kms_close_device(dev);
        assert(core_detach_info);
        assert(win0_detach_debug);
        assert(channel_failures == 2); /* Failed core detach and free only. */
        assert(gpu_closes == 2 && core_frees == 1 && client_frees == 1);
        assert(freed_windows == (1U << NV_RS_KMS_MAX_HEADS) - 1);
    }}
    /* The window buffer stays DMA-owned until the RM client free succeeds. */
    struct nv_rs_kms_device *dev = NULL;
    fail_head = 1;
    irq_calls = gpu_closes = client_frees = dma_frees = 0;
    detached_windows = freed_windows = core_frees = 0;
    mock_free_client_st = 0x56U;
    assert(kms_open_device(0x10U, &dev) == -EIO && !dev);
    assert(!nv_rs_kms_creating);
    assert(!dma_frees && client_frees && !list_empty(&nv_rs_retained_session_list));
    assert(!irq_calls && gpu_closes == 1);
    mock_free_client_st = 0U;
    fail_head = NV_RS_KMS_MAX_HEADS;
    assert(kms_open_device(0x10U, &dev) == 0 && dev);
    assert(!nv_rs_kms_creating);
    assert(list_empty(&nv_rs_retained_session_list) && released_client == 0xc1d00001U);
    assert(dma_frees == 3 && dev->win_ready[1]);
    detached_windows = freed_windows = core_frees = client_frees = 0;
    kms_close_device(dev);
    released_client = 0;
    probe_channels = false;
}}

/* nvidia_rs_drm publishes its node whether or not the RM open works. Without it the device holds no power reference,
 * so no register may stay mapped: the close would read a GPU that can be powered down. */
static void test_failed_rm_open(void) {{
    struct nv_rs_kms_device *dev = NULL;

    rm_open_fails = true;
    assert(kms_open_device(0x10U, &dev) == 0 && dev);
    assert(!dev->rm_open && dev->h_client == 0U && !dev->disp_bar0 && !dev->disp_fe);
    assert(maps == 2 && unmaps == 2);
    kms_close_device(dev);
    assert(maps == 2 && unmaps == 2);
    rm_open_fails = false;
}}

int main(void) {{
    test_partial_window_open();
    test_failed_rm_open();
    struct nv_rs_kms_device *old_dev = NULL, *new_dev = NULL;
    pthread_t th;

    struct nv_rs_kms_device *other_dev = NULL, *other_ref = NULL;
    assert(kms_open_device(0x20U, &other_dev) == 0 && other_dev != NULL);
    assert(kms_open_device(0x10U, &old_dev) == 0 && old_dev != NULL);
    old_dev->h_client = 0xc1d00001U;
    old_dev->dsc_teardown_sink_mask = 0x2000U;

    assert(pthread_create(&th, NULL, closer_thread, old_dev) == 0);
    pthread_mutex_lock(&sync_m);
    while (!entered_teardown)
        pthread_cond_wait(&sync_c, &sync_m);
    pthread_mutex_unlock(&sync_m);

    /* Wait for the same-GPU opener to block inside wait_event during teardown. */
    pthread_t open_th;
    struct opener_arg oa = {{ .gpu = 0x10U, .out = NULL, .rc = -1, .done = false }};
    pthread_mutex_lock(&nv_rs_kms_close_wq.m);
    open_wait_entered = false;
    pthread_mutex_unlock(&nv_rs_kms_close_wq.m);
    mock_teardown_return = false; /* Simulate failed sink teardown preserved across close! */
    assert(pthread_create(&open_th, NULL, opener_fn, &oa) == 0);

    struct timespec dl;
    clock_gettime(CLOCK_REALTIME, &dl);
    dl.tv_sec += 5;
    pthread_mutex_lock(&nv_rs_kms_close_wq.m);
    while (!open_wait_entered) {{
        int wr = pthread_cond_timedwait(&nv_rs_kms_close_wq.c, &nv_rs_kms_close_wq.m, &dl);
        assert(wr == 0 || open_wait_entered);
    }}
    pthread_mutex_unlock(&nv_rs_kms_close_wq.m);
    assert(!atomic_load(&oa.done));

    /* Final close serializes fresh opens with nv_rs_kms_open_lock. Taking
     * another reference to a live, unrelated GPU must still make progress. */
    assert(pthread_mutex_trylock(&nv_rs_kms_open_lock) == EBUSY);
    assert(kms_open_device(0x20U, &other_ref) == 0);
    assert(other_ref == other_dev && other_dev->refcount == 2U);
    assert(!atomic_load(&oa.done));

    pthread_mutex_lock(&sync_m);
    assert(!new_open_finished);
    allow_teardown_finish = true;
    pthread_cond_broadcast(&sync_c);
    pthread_mutex_unlock(&sync_m);

    assert(pthread_join(th, NULL) == 0);
    assert(pthread_join(open_th, NULL) == 0);
    assert(oa.rc == 0 && oa.out != NULL && new_open_finished && atomic_load(&oa.done));
    new_dev = oa.out;
    /* Major C1i8b: failed DSC sink teardown across final close MUST remain pending on reopen! */
    assert(new_dev->dsc_teardown_sink_mask == 0x2000U);
    /* Major C21bc: if a subsequent reopen fails RM root alloc (h_client == 0) and closes,
     * the retained sink-disable cleanup MUST NOT be lost before the next healthy open! */
    mock_teardown_return = false;
    kms_close_device(new_dev);
    mock_init_rm_ok = false;
    struct nv_rs_kms_device *no_rm_dev = NULL;
    assert(kms_open_device(0x10U, &no_rm_dev) == 0 && no_rm_dev != NULL && no_rm_dev->h_client == 0U);
    assert(no_rm_dev->dsc_teardown_sink_mask == 0U);
    kms_close_device(no_rm_dev);
    mock_init_rm_ok = true;
    struct nv_rs_kms_device *healthy_dev = NULL;
    assert(kms_open_device(0x10U, &healthy_dev) == 0 && healthy_dev != NULL && healthy_dev->h_client != 0U);
    assert(healthy_dev->dsc_teardown_sink_mask == 0x2000U);
    healthy_dev->dsc_teardown_sink_mask = 0U;
    mock_teardown_return = true;
    kms_close_device(healthy_dev);
    kms_close_device(other_ref);
    kms_close_device(other_dev);

    /* Major C4IMm + Minor C4IMm + Minor C4IMv:
     * 1) Unretired unquiesced session for GPU 0x10 causes kms_open_device(0x10) to return -EBUSY
     *    instead of publishing a new device before RM confirms root teardown.
     * 2) While GPU 0x10's retirement is blocked inside kms_rm_free_status, opening unrelated GPU 0x20
     *    AND fast-path opening already-live GPU 0x30 complete IMMEDIATELY without blocking!
     * 3) Once root FREE succeeds, GPU 0x10 opens cleanly and adopts BOTH DSC!
     * 4) Late mask delivery while a live device exists delivers directly into the live device! */
    {{
        struct nv_rs_kms_device *live30 = NULL, *live30_b = NULL, *dev20 = NULL, *dev10 = NULL;
        assert(kms_open_device(0x30U, &live30) == 0 && live30 != NULL);

        struct nv_rs_kms_retained_session *rs = calloc(1, sizeof(*rs));
        assert(rs != NULL);
        INIT_LIST_HEAD(&rs->link);
        INIT_LIST_HEAD(&rs->retained_mem_list);
        rs->gpu_id = 0x10U;
        rs->h_client = 0xc1d09999U;
        rs->unquiesced_sink_mask = 0x2000U;
        mutex_lock(&nv_rs_kms_lock);
        list_add_tail(&rs->link, &nv_rs_retained_session_list);
        mutex_unlock(&nv_rs_kms_lock);

        /* Root FREE still failing -> kms_open_device(0x10) returns -EBUSY! */
        mock_free_client_st = 0x56U;
        mock_pause_free_client = 0U;
        assert(kms_open_device(0x10U, &dev10) == -EBUSY && dev10 == NULL);

        /* Now pause GPU 0x10 inside kms_rm_free_status during kms_open_device(0x10):
         * unrelated GPU 0x20 AND already-live GPU 0x30 fast-path MUST NOT block! */
        mock_free_client_st = 0U;
        mock_pause_free_client = 0xc1d09999U;
        entered_retire_free = false;
        allow_retire_free_finish = false;
        teardown_finished = true;
        struct opener_arg oa10 = {{ .gpu = 0x10U, .out = NULL, .rc = -1, .done = false }};
        pthread_t th10;
        assert(pthread_create(&th10, NULL, opener_fn, &oa10) == 0);
        pthread_mutex_lock(&sync_m);
        while (!entered_retire_free)
            pthread_cond_wait(&sync_c, &sync_m);
        pthread_mutex_unlock(&sync_m);
        assert(!atomic_load(&oa10.done));

        /* Unrelated GPU 0x20 first-open + live GPU 0x30 fast-path open succeed immediately! */
        assert(kms_open_device(0x20U, &dev20) == 0 && dev20 != NULL);
        assert(kms_open_device(0x30U, &live30_b) == 0 && live30_b == live30 && live30->refcount == 2U);
        assert(!atomic_load(&oa10.done));

        /* Release GPU 0x10 retirement -> opens cleanly and adopts the DSC masks! */
        pthread_mutex_lock(&sync_m);
        allow_retire_free_finish = true;
        pthread_cond_broadcast(&sync_c);
        pthread_mutex_unlock(&sync_m);
        assert(pthread_join(th10, NULL) == 0);
        assert(oa10.rc == 0 && oa10.out != NULL);
        assert(released_client == 0xc1d09999U);
        dev10 = oa10.out;
        assert(dev10->dsc_teardown_sink_mask == 0x2000U);
        assert(dev10->heads[0].hw_pending_cleanup_dpy_mask == 0x2000U);

        /* Direct delivery into an already-live device (e.g. retirement completing while live)! */
        mutex_lock(&nv_rs_kms_lock);
        kms_dp_retain_masks_locked(0x30U, 0x0800U, 0x0800U, 0x0800U);
        mutex_unlock(&nv_rs_kms_lock);
        assert(live30->dsc_teardown_sink_mask == 0x0800U);
        assert(live30->heads[0].hw_pending_cleanup_dpy_mask == 0x0800U);

        /* Minor C5Pi8 + C5tMj: Exercise authorized DPMS ON through nv_rs_modeset_set_dpy_attribute()!
         * a failed RM ON is reported, and neither result touches pending DSC cleanup. */
        {{
            struct nv_rs_modeset_file mf;
            struct {{ u32 dev_h, disp_h, dpy_id, attr; s64 val; u32 out_pad[2]; }} dpms_req;
            struct nv_rs_kms_ioctl_params ip;

            memset(&mf, 0, sizeof(mf));
            pthread_mutex_init(&mf.lock, NULL);
            mf.is_owner = true;
            mf.slot.rm_device_id = 0U;
            mf.slot.num_disps = 1U;
            mf.slot.num_heads = 2U;
            mf.slot.kms_dev = live30;
            memset(&dpms_req, 0, sizeof(dpms_req));
            dpms_req.dev_h = 1U;
            dpms_req.disp_h = 1U;
            dpms_req.dpy_id = 0x0800U;
            dpms_req.attr = 29U; /* NV_KMS_DPY_ATTRIBUTE_DPMS */
            dpms_req.val = 0;    /* DPMS ON */
            ip.address = (u64)(uintptr_t)&dpms_req;
            ip.size = 32U;

            pwr_set_calls = 0U;
            pwr_set_last_dpy = 0U;
            pwr_set_last_on = false;
            mock_pwr_set_rc = -EIO;
            mock_dpms = 2;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == -EIO);
            assert(mock_dpms == 2); /* the readable value stays with the monitor's state */
            assert(pwr_set_calls == 1U && pwr_set_last_dpy == 0x0800U && pwr_set_last_on);
            assert(live30->dsc_teardown_sink_mask == 0x0800U);
            assert(live30->heads[0].hw_pending_cleanup_dpy_mask == 0x0800U);

            mock_pwr_set_rc = 0;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == 0);
            assert(mock_dpms == 0);
            assert(pwr_set_calls == 2U && pwr_set_last_dpy == 0x0800U && pwr_set_last_on);

            /* No room for the readable value: refused, with the monitor's power unchanged. */
            mock_attrs_full = true;
            dpms_req.val = 1; /* DPMS OFF */
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == -ENOSPC && pwr_set_calls == 2U);
            assert(mock_dpms == 0);
            /* DPMS ON is the default, so it needs no room. */
            dpms_req.val = 0;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == 0);
            assert(mock_dpms == 0);
            assert(pwr_set_calls == 3U && pwr_set_last_dpy == 0x0800U && pwr_set_last_on);
            mock_attrs_full = false;
            assert(live30->dsc_teardown_sink_mask == 0x0800U);
            assert(live30->heads[0].hw_pending_cleanup_dpy_mask == 0x0800U); /* DSC still pending! */

            live30->dsc_teardown_sink_mask = 0U;
            live30->dsc_teardown_fec_mask = 0U;
            live30->dsc_teardown_fec_ready_mask = 0U;
            live30->heads[0].hw_pending_cleanup_dpy_mask = 0x0800U;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == 0);
            assert(pwr_set_calls == 4U && pwr_set_last_dpy == 0x0800U && pwr_set_last_on);

            /* DP sinks now route DPMS through kms_set_monitor_power_gsp() (DPCD 0x00600 D0/D3);
             * verify success and error/rollback paths keep pending DSC cleanup intact. */
            live30->dp_dpy_mask = 0x0800U;
            live30->heads[0].hw_pending_cleanup_dpy_mask = 0x0800U;
            pwr_set_calls = 0U;
            mock_dpms = 3;
            mock_pwr_set_rc = -EOPNOTSUPP;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == -EOPNOTSUPP);
            assert(mock_dpms == 3);
            assert(pwr_set_calls == 1U && pwr_set_last_dpy == 0x0800U && pwr_set_last_on);
            assert(live30->heads[0].hw_pending_cleanup_dpy_mask == 0x0800U);
            mock_pwr_set_rc = 0;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == 0);
            assert(mock_dpms == 0);
            assert(pwr_set_calls == 2U && pwr_set_last_dpy == 0x0800U && pwr_set_last_on);
            assert(live30->heads[0].hw_pending_cleanup_dpy_mask == 0x0800U);
            live30->dp_dpy_mask = 0U;

            /* Delegated DPMS checks display scope and bounds heads to min(num_heads, MAX_HEADS):
             * on a 2-head device, a MODESET grant for nonexistent head 3 cannot authorize DPMS,
             * revoked display 0x0800 returns -EPERM, and an existing head with display 0x0400 succeeds. */
            mf.is_owner = false;
            mf.slot.num_heads = 2U;
            mf.perm_head_mask = 1U << 3;
            mf.perm_dpy_mask = 0x0400U;
            dpms_req.dpy_id = 0x0400U;
            pwr_set_calls = 0U;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == -EPERM);
            assert(pwr_set_calls == 0U);

            mf.perm_head_mask = 1U << 1;
            dpms_req.dpy_id = 0x0800U;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == -EPERM);
            assert(pwr_set_calls == 0U);
            dpms_req.dpy_id = 0x0400U;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == 0);
            assert(pwr_set_calls == 1U && pwr_set_last_dpy == 0x0400U && pwr_set_last_on);

            /* num_heads above NV_RS_KMS_MAX_HEADS clamps cleanly (stub asserts head < MAX_HEADS). */
            mf.slot.num_heads = NV_RS_KMS_MAX_HEADS + 2U;
            mf.perm_head_mask = 0U;
            pwr_set_calls = 0U;
            assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == -EPERM);
            assert(pwr_set_calls == 0U);
        }}

        mock_pause_free_client = 0U;
        dev10->dsc_teardown_sink_mask = 0U;
        kms_close_device(dev10);
        kms_close_device(dev20);
        kms_close_device(live30_b);
        kms_close_device(live30);
    }}
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "open_close_sync_probe"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-pthread", "-x", "c", "-", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "open_device_waits_for_final_close_dsc_teardown", cwd=tmp)

    def test_head_cleanup_update_keeps_bits_set_by_a_closing_device(self):
        source = MODESET_SOURCE.read_text()
        update_fn = extract_function(source, "static void kms_dp_update_head_cleanup(")
        for name in (
            "static bool kms_dp_drain_head_pending_mask(",
            "static void kms_dp_record_rollback_cleanup(",
            "static int kms_hw_commit_head(",
        ):
            self.assertNotRegex(extract_function(source, name), r"hw_pending_cleanup_dpy_mask\s*(\||&)?=[^=]")
        harness = f"""
#include <assert.h>
#include <stdint.h>
typedef uint32_t u32;
struct nv_rs_kms_head_state {{ u32 hw_pending_cleanup_dpy_mask; }};
static struct nv_rs_kms_head_state head;
static int nv_rs_kms_lock, held;
/* The closing device adds 0x2000 while the commit waits for the lock. */
static void mutex_lock(int *m) {{ (void)m; assert(!held++); head.hw_pending_cleanup_dpy_mask |= 0x2000U; }}
static void mutex_unlock(int *m) {{ (void)m; assert(held-- == 1); }}
{update_fn}
int main(void)
{{
    head.hw_pending_cleanup_dpy_mask = 0x0800U;
    kms_dp_update_head_cleanup(&head, 0U, 0x0800U);
    assert(head.hw_pending_cleanup_dpy_mask == 0x2000U && !held);
    kms_dp_update_head_cleanup(&head, 0x0400U, 0U);
    assert(head.hw_pending_cleanup_dpy_mask == 0x2400U && !held);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "head_cleanup_update_keeps_closing_bits", cwd=tmp)

    def test_rebind_preserves_old_head_cleanup_until_handoff(self):
        source = MODESET_SOURCE.read_text()
        mark_fn = extract_function(
            source, "static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,\n\t\t\t\t    u32 fec_bits, u32 fec_ready_bits)\n{"
        )
        pending_fn = extract_function(source, "static u32 kms_dp_pending_dsc_mask_locked(const struct nv_rs_kms_device *dev)\n{") + "\n" + extract_function(
            source, "static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev)\n{"
        )
        needs_quiesce_fn = extract_function(
            source, "static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *hs)\n{"
        )
        drain_fn = (
            extract_function(source, "static void kms_dp_update_head_cleanup(")
            + "\n"
            + extract_function(source, "static bool kms_dp_dpy_owned_by_other_head(")
            + "\n"
            + extract_function(source, "static bool kms_dp_drain_head_pending_mask(")
        )
        rollback_fn = extract_function(source, "static void kms_dp_record_rollback_cleanup(")
        quiesce_enable_fn = extract_function(
            source, "static int kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *dev,\n\t\t\t\t\t   u32 head, u32 new_dpy_id, bool audio_returns)\n{"
        )
        commit_fn = extract_function(source, "static int kms_hw_commit_head(")
        unresolved_fn = extract_function(source, "static bool kms_scanout_vram_unresolved(")
        head_defines = "\n".join(line for line in source.splitlines()
                                 if line.startswith(("#define NVDISP_HEAD_", "#define NVDISP_CORE_HEAD_BASE ",
                                                     "#define NVDISP_SOR_PROTO_",
                                                     "#define NV_KMS_AUDIO_CLEANUP_MUTE ")))
        harness = f"""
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

#define __KERNEL__
#define __iomem
#define smp_load_acquire(p) (*(p))
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_CONN_DP   1U
#define NV_RS_KMS_CONN_HDMI 2U
#define NV_RS_KMS_CONN_EDP  3U
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
#define NVDISP_CORE_SOR_SET_CTRL_BASE 0x0300U
#define NVDISP_CORE_WIN_SET_CTRL_BASE 0x1000U
#define NVDISP_CORE_WIN_FMT_BOUNDS_OFF 0x04U
#define NVDISP_CORE_WIN_MAX_SCALE_OFF 0x0cU
#define NVDISP_CORE_WIN_USAGE_BOUNDS_OFF 0x10U
#define NVDISP_CORE_UPDATE 0x0200U
#define NVDISP_SCALE_FACTOR_1X_XY 0x00100010U
{head_defines}
#define NVDISP_WIN_SET_SIZE 0x0100U
#define NVDISP_WIN_SET_STORAGE 0x0104U
#define NVDISP_WIN_SET_PARAMS 0x0108U
#define NVDISP_WIN_SET_PLANAR_STRG0 0x010cU
#define NVDISP_WIN_SET_SURF_HI_ISO0 0x0110U
#define NVDISP_WIN_SET_SURF_LO_ISO0 0x0114U
#define NVDISP_WIN_SET_CTX_DMA_ISO0 0x0118U
#define NVDISP_WIN_SET_OFFSET_ISO0 0x011cU
#define NVDISP_WIN_ARMED 0x0800U
#define NVDISP_WIN_SET_POINT_IN0 0x0290U
#define NVDISP_WIN_SET_CROPPED_SIZE_IN 0x0120U
#define NVDISP_WIN_SET_SIZE_OUT 0x0124U
#define NVDISP_WIN_SET_CONTROL 0x0128U
#define NVDISP_WIN_PRESENT_CTRL_NON_TEARING 0x00000001U
#define NVDISP_WIN_PRESENT_CTRL_IMMEDIATE   (1U << 4)
#define NVDISP_WIN_UPDATE 0x0200U
#ifndef ETIMEDOUT
#define ETIMEDOUT 110
#endif
#define pr_warn(...) ((void)0)
static inline void pr_info(const char *fmt, ...) {{ (void)fmt; }}
static u32 warnings;
static inline void count_warning(const char *fmt, ...) {{ (void)fmt; warnings++; }}
#define pr_warn_ratelimited count_warning
static int nv_rs_kms_lock, nv_rs_dp_sink_lock, hdmi_aux;
static void mock_mutex(int *m, int lock) {{
    if (m == &hdmi_aux) {{
        assert(*m != lock);
        *m = lock;
    }}
}}
#define mutex_lock(m) mock_mutex(m, 1)
#define mutex_unlock(m) mock_mutex(m, 0)
#define kms_dp_aux_mutex(d, id) (&hdmi_aux)
/* One register, the armed surface of a window: it reads as non-zero until poll_sleeps reaches armed_until. */
static const void *armed_reg;
static u32 armed_until, poll_sleeps;
static inline u32 readl(const void *p) {{
    u32 v;

    if (p == armed_reg)
        return poll_sleeps < armed_until ? 0x1234U : 0U;
    memcpy(&v, p, sizeof(v));
    return v;
}}
#define usleep_range(a, b) (poll_sleeps++)
#define writel(v, p) ((void)(v), (void)(p))

struct nv_rs_kms_mode_timings {{
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
}};
struct page;
struct nv_rs_kms_memory {{
    u64 handle_id;
    u64 size;
    u8 block_linear, is_vidmem, no_scanout, has_surface_params;
    u32 surface_layout, log2_gobs_per_block_y, pitch_in_blocks;
    u64 vram_offset;
    u32 rm_mem_handle, rm_ctxdma_handle;
    struct page **pages;
}};
#include "nv_rs_surface_valid.h"
{extract_block(source, "struct nv_rs_dp_dsc_plan {", "};")}
struct nv_rs_modeset_dma_buf {{ void *cpu_va; }};
#define NV_RS_KMS_ELD_MAX_BYTES 96U
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
{hdmi_abi()}
struct nv_rs_kms_head_state {{
    struct nv_rs_hdmi_output hw_hdmi;
    u8 active; u32 dpy_id, flip_seq; bool hw_win_off, hw_win_off_unconfirmed;
    bool hw_active, hw_detach_pending, hw_disable_cleanup_pending, hw_dsc_enabled, hw_10bpc, crc_notifier_ready, hw_audio_active;
    u32 hw_dpy_id, hw_pending_cleanup_dpy_mask, hw_sor, hw_sor_proto, hw_cursor_w, crc_notifier_ctxdma;
    u32 hw_audio_dpy_id, hw_audio_cleanup_mask, hw_audio_cleanup_dpy_id;
    int vblank_irq_slot;
    bool vblank_irq_armed;
    u8 hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES], hw_audio_eld_len, hw_audio_max_freq;
    u64 hw_cursor_handle_id;
    struct nv_rs_kms_mode_timings mode, hw_mode;
    struct nv_rs_dp_dsc_plan hw_dsc_plan, pending_dsc_plan;
}};
struct nv_rs_kms_device {{
    bool rm_open; u32 gpu_id;
    bool rm_disp_ready, connector_probe_ok, has_physical_connectors, hw_channels_ready;
    bool dp_manual_enabled;
    int commit_lock; u32 h_client;
    u32 ca_boot_dpy, ca_boot_head, ca_boot_sor, num_heads, hdmi_changed;
    int conn_probe_lock;
    struct {{ u32 revoked; }} hdmi;
    struct {{
        u32 core_channel_class, window_channel_class, cursor_channel_class, max_sors;
        u8 generic_page_kind, page_kind_generation, sector_layout;
        bool is_gsp_rm;
    }} caps;
    void __iomem *disp_bar0;
    bool notify_ready;
    struct nv_rs_modeset_dma_buf core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask, dsc_teardown_sleep_mask, dsc_disconnected_mask;
    u32 dp_link_down_mask;
    u32 hdmi_pending_disable_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
}};
struct nv_rs_kms_head_commit {{
    u32 src_x, src_y, src_w, src_h;
    u32 head, enable, dpy_id, connector_type, sor_index, fb_width, fb_height, fb_pitch, fb_format, fb_offset;
    u64 fb_modifier, primary_dma_addr;
    u8 tearing, hdmi_modeset, primary_dma_valid;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem, *cursor_mem;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
    u8 audio_eld[NV_RS_KMS_ELD_MAX_BYTES], audio_eld_len, audio_max_freq;
}};

struct nv_rs_kms_mem_entry {{ u32 pad; struct nv_rs_kms_memory mem; u8 scanout_vram_valid; }};
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
{unresolved_fn}
static bool mock_make_room_ok = true;
static bool mock_win_room_ok = true;
static bool mock_core_room_ok = true;
static u32 mock_core_room_fail_ge = 0U;
static u32 sleep_restored_mask = 0U;
static bool mock_idle_ok = true;
static bool mock_link_train_ok = true;
static bool check_detach, expected_addr, audio_preserved;
static u32 expected_latches, latch_waits;
static bool mock_link_train_dsc = false;
static bool mock_teardown_ok = true;
static int mock_validate_mode_rc = 0;
static u32 core_idle_waits, hdmi_packet_calls, audio_enable_calls, audio_enable_idle_waits, audio_disable_calls;
static u32 core_update_put[8], core_update_n; /* by core UPDATE: the PUT that covers it */
static u32 core_kick_updates; /* the core UPDATEs that the last PUT sent to the core covers */
static u32 core_idle_kicks, core_idle_updates; /* kickoffs, and UPDATEs they covered, when the last wait began */
#define atomic_read(v) (*(v))
static bool frl_fault, disable_fault;
static u32 hdmi_depth = 8, hdmi_enable_calls, hdmi_disable_calls, frl_calls, trained_rate;
static u32 enable_hpd, train_hpd, room_hpd, audio_hpd;
static bool audio_partial;
static struct nv_rs_modeset_dma_buf *hpd_pb;
static u32 *changed_on_room;
static u32 detach_kickoff_calls = 0, link_train_calls = 0, pwr_on_calls = 0, pwr_off_calls = 0, teardown_calls = 0;
static struct nv_rs_modeset_dma_buf *win_pb_watch;
static struct {{ u32 m, d, put; }} win_log[32]; /* put: the PUT that covers the method */
static u32 win_log_n = 0;
static u32 win_room; /* what is left of the last reservation in the window ring */
static u32 core_room; /* what is left of the reservation in the core ring */
static struct nv_rs_modeset_dma_buf *core_pb_watch;
static void *core_ctrl_watch;
static struct {{ u32 n, d; }} core_log[0x8000 / 4]; /* by method: how often it was sent, and the last value */
static const void *kick_log[8];
static u32 kick_log_n;
static const void *win_ctrl_watch;
static u32 win_kick_put; /* the last PUT sent to the window */
static u32 win_kickoffs;
static void clear_logs(void) {{
    win_log_n = kick_log_n = win_kick_put = win_kickoffs = core_update_n = core_kick_updates = poll_sleeps = warnings = 0U;
    memset(core_log, 0, sizeof(core_log));
}}
/* The core was sent a method n times, the last time with d. The count tells a method sent as 0 from one never sent. */
static bool core_sent(u32 m, u32 n, u32 d) {{ return core_log[m / 4U].n == n && core_log[m / 4U].d == d; }}
/* The offsets here and in the class matrix below are written out from NVIDIA's class headers (580.178.04, clc37d.h to
 * clca7d.h, NVxxxD_HEAD_SET_*), not taken from the driver's macros: a wrong macro must not move the expectation too.
 * The cursor methods of one core update; ctrl_n counts the control word of a detach before it as well. */
static void check_cursor_methods(u32 hbase, u32 cls, bool cursor, u32 ctrl_n) {{
    bool c9 = cls >= 0xc97dU;
    u32 ctx_n = c9 ? 0U : 1U, addr_n = c9 && cursor ? 1U : 0U;
    u32 ctx = !c9 && cursor ? 0x77U : 0U;

    assert(core_sent(hbase + 0x09cU /* CONTROL_CURSOR */, ctrl_n,
                     cursor ? 0x800001cfU : cls == 0xc37dU ? 0U : 0xcfU));
    assert(core_sent(hbase + 0x0a0U /* CONTROL_CURSOR_COMPOSITION */, 1U, 0x000072ffU));
    assert(core_sent(hbase + 0x098U /* PRESENT_CONTROL_CURSOR */, cursor ? 1U : 0U, 0U));
    assert(core_sent(hbase + 0x088U /* CONTEXT_DMA_CURSOR(0) */, ctx_n, ctx));
    assert(core_sent(hbase + 0x08cU /* CONTEXT_DMA_CURSOR(1) */, ctx_n, ctx));
    assert(core_sent(hbase + 0x090U /* OFFSET_CURSOR(0) */, ctx_n, 0U));
    assert(core_sent(hbase + 0x094U /* OFFSET_CURSOR(1) */, ctx_n, 0U));
    assert(core_sent(hbase + 0x170U /* SURFACE_ADDRESS_HI_CURSOR */, addr_n, addr_n ? 0x1U : 0U));
    assert(core_sent(hbase + 0x178U /* SURFACE_ADDRESS_LO_CURSOR */, addr_n, addr_n ? 0x23456005U : 0U));
}}
/* The window was sent exactly a window-off, up to its UPDATE. */
static bool win_log_is_off(bool addr) {{
    return win_log_n == 3U &&
           win_log[0].m == (addr ? NVDISP_WIN_SET_SURF_HI_ISO0 : NVDISP_WIN_SET_CTX_DMA_ISO0) && win_log[0].d == 0U &&
           win_log[1].m == (addr ? NVDISP_WIN_SET_SURF_LO_ISO0 : NVDISP_WIN_SET_OFFSET_ISO0) && win_log[1].d == 0U &&
           win_log[2].m == NVDISP_WIN_UPDATE && win_log[2].d == 1U && win_kick_put == win_log[2].put;
}}

struct nv_rs_kms_dp_sink {{ u32 unused; }};
static void kms_dp_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id,
                             struct nv_rs_kms_dp_sink *out) {{
    (void)dev; (void)dpy_id;
    if (out)
        memset(out, 0, sizeof(*out));
}}
static int kms_validate_hdmi_output_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
                                           const struct nv_rs_kms_mode_timings *mode,
                                           bool is_10bpc, bool confirmed_only,
                                           struct nv_rs_hdmi_output *hdmi) {{
    (void)dev; (void)dpy_id; (void)mode; (void)is_10bpc; (void)confirmed_only;
    if (hdmi) {{
        hdmi->bpc = hdmi_depth;
        hdmi->frl_rate = hdmi_depth == 10 ? 3 : 0;
    }}
    return 0;
}}
static int kms_validate_mode_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
                                    u32 connector_type, u32 sor_index,
                                    const struct nv_rs_kms_mode_timings *mode,
                                    const struct nv_rs_kms_dp_sink *sink, bool is_10bpc) {{
    u64 pclk_hz;
    (void)dpy_id; (void)connector_type; (void)sor_index; (void)sink; (void)is_10bpc;
    if (!dev || !mode || mode->pixel_clock_khz == 0U ||
        mode->hdisplay == 0U || mode->vdisplay == 0U)
        return -EINVAL;
    pclk_hz = (u64)mode->pixel_clock_khz * 1000ULL;
    if (dev->caps.core_channel_class != 0U &&
        dev->caps.core_channel_class < 0xc97dU && pclk_hz > 0x7fffffffULL)
        return -EINVAL;
    return mock_validate_mode_rc;
}}

    static bool nvdisp_fourcc_is_10bpc(u32 f) {{ return f == 10U; }}
    static u32 nvdisp_fourcc_to_hw_fmt(u32 c, u32 f) {{ (void)c; (void)f; return 0xcfU; }}
static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {{
    (void)c; (void)put;
    if (pb == win_pb_watch)
        win_room = n;
    if (!mock_make_room_ok || !(pb == win_pb_watch ? mock_win_room_ok : mock_core_room_ok))
        return false;
    if (pb != win_pb_watch && mock_core_room_fail_ge != 0U && n >= mock_core_room_fail_ge)
        return false;
    if (pb == hpd_pb)
        *changed_on_room |= room_hpd;
    /* A smaller request does not take back what an earlier one of the same commit found free. */
    if (pb != win_pb_watch && core_room < n)
        core_room = n;
    return true;
}}
static u32 window_ctx, window_offset, window_lo;
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{
    if (pb == win_pb_watch) {{
        assert(win_room >= 8U);
        win_room -= 8U;
        if (win_log_n < 32U) {{
            win_log[win_log_n].m = m;
            win_log[win_log_n].put = *put + 8U;
            win_log[win_log_n++].d = d;
        }}
    }} else {{
        assert(core_room >= 8U);
        core_room -= 8U;
        if (pb == core_pb_watch) {{
            core_log[m / 4U].n++;
            core_log[m / 4U].d = d;
            if (m == NVDISP_CORE_UPDATE && core_update_n < 8U)
                core_update_put[core_update_n++] = *put + 8U;
        }}
    }}
    if (m == NVDISP_WIN_SET_CTX_DMA_ISO0) window_ctx = d;
    if (m == NVDISP_WIN_SET_OFFSET_ISO0) window_offset = d;
    if (m == NVDISP_WIN_SET_SURF_LO_ISO0) window_lo = d;
    *put += 8U;
}}
static void nvdisp_pb_kickoff(void *c, u32 put) {{
    detach_kickoff_calls++;
    if (c == win_ctrl_watch) {{
        win_kick_put = put;
        win_kickoffs++;
    }}
    if (c == core_ctrl_watch) {{
        core_kick_updates = 0U;
        while (core_kick_updates < core_update_n && core_update_put[core_kick_updates] <= put)
            core_kick_updates++;
    }}
    if (kick_log_n < 8U)
        kick_log[kick_log_n++] = c;
}}
static u32 *newer_put; /* another commit sends to this window during the wait */
static bool nvdisp_pb_wait_idle(void *c, u32 put) {{ (void)c; (void)put; if (newer_put) (*newer_put)++; return mock_idle_ok; }}
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 fb) {{ (void)d; (void)dpy; return fb; }}
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u32 frl_rate) {{
    (void)d; (void)dpy;
    if (ct == NV_RS_KMS_CONN_HDMI)
        return frl_rate ? NVDISP_SOR_PROTO_HDMI_FRL : NVDISP_SOR_PROTO_SINGLE_TMDS_A;
    return NVDISP_SOR_PROTO_DP_A;
}}
static int kms_set_hdmi_enable_rm(struct nv_rs_kms_device *d, u32 dpy, bool on) {{
    assert(dpy && hdmi_aux);
    if (on) {{
        hdmi_enable_calls++;
        d->hdmi_changed |= enable_hpd;
    }} else {{
        hdmi_disable_calls++;
        if (disable_fault)
            return -EIO;
    }}
    return 0;
}}
static bool kms_train_hdmi_frl_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 rate) {{
    assert(dpy && hdmi_aux);
    frl_calls++;
    trained_rate = rate;
    d->hdmi_changed |= train_hpd;
    return !frl_fault;
}}
{extract_function(source, "static u32 nvdisp_cursor_ctrl_disabled(")}
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *d, u32 h, s32 x, s32 y) {{ (void)d; (void)h; (void)x; (void)y; }}
static int mock_rearm_vblank_rc = 0;
static int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head) {{ (void)gpu_id; (void)head; return mock_rearm_vblank_rc; }}
static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre_modeset) {{
    (void)d;
    audio_disable_calls++;
    if (hs->hw_audio_active) {{
        hs->hw_audio_cleanup_dpy_id = hs->hw_audio_dpy_id;
        hs->hw_audio_cleanup_mask = 1U;
        hs->hw_audio_active = false;
    }}
    if (audio_hpd) {{
        assert(!pre_modeset);
        hs->hw_audio_dpy_id = 0U;
    }}
    if (pre_modeset) {{ /* the sound device stays until the mode set is through */
        audio_preserved = true;
        return;
    }}
    hs->hw_audio_cleanup_mask = hs->hw_audio_cleanup_dpy_id = 0U;
}}
static bool kms_wait_core_idle_gsp(struct nv_rs_kms_device *d) {{
    (void)d;
    core_idle_waits++;
    core_idle_kicks = kick_log_n;
    core_idle_updates = core_kick_updates;
    return true;
}}
static void kms_send_hdmi_packets_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 head) {{
    (void)d; (void)dpy; (void)head;
    assert(core_idle_waits == ++hdmi_packet_calls);
}}
static void kms_audio_enable_head(struct nv_rs_kms_device *d, u32 head, struct nv_rs_kms_head_state *hs, const struct nv_rs_kms_head_commit *c) {{
    (void)head;
    if (audio_hpd) {{
        d->hdmi_changed |= audio_hpd;
        if (audio_partial) {{
            /* The stream was unmuted but publishing ELD failed. */
            hs->hw_audio_cleanup_dpy_id = c->dpy_id;
            hs->hw_audio_cleanup_mask = NV_KMS_AUDIO_CLEANUP_MUTE;
        }} else {{
            hs->hw_audio_active = true;
            hs->hw_audio_dpy_id = c->dpy_id;
            hs->hw_audio_eld_len = c->audio_eld_len;
            hs->hw_audio_max_freq = c->audio_max_freq;
            memcpy(hs->hw_audio_eld, c->audio_eld, c->audio_eld_len);
        }}
    }}
    audio_enable_calls++;
    audio_enable_idle_waits = core_idle_waits;
}}
static int __attribute__((unused)) kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 dpy, bool on) {{
    (void)d; (void)dpy;
    if (on)
        pwr_on_calls++;
    else
        pwr_off_calls++;
    return 0;
}}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *dev, u32 dpy_id) {{
    teardown_calls++;
    if (!mock_teardown_ok &&
        ((dev->dsc_teardown_sink_mask | dev->dsc_teardown_fec_mask |
          dev->dsc_teardown_sleep_mask) & dpy_id) != 0U)
        return false;
    if ((dev->dsc_teardown_sleep_mask & dpy_id) != 0U &&
        (dev->dp_link_down_mask & dpy_id) != 0U)
        sleep_restored_mask |= dpy_id;
    dev->dsc_teardown_sink_mask &= ~dpy_id;
    dev->dsc_teardown_fec_mask &= ~dpy_id;
    dev->dsc_teardown_fec_ready_mask &= ~dpy_id;
    dev->dsc_teardown_sleep_mask &= ~dpy_id;
    return true;
}}
static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u32 sor, u32 head,
                                  u32 proto, const struct nv_rs_kms_mode_timings *m, u64 pclk_hz,
                                  bool is_10bpc, bool prev_dsc, struct nv_rs_dp_dsc_plan *out_plan) {{
    (void)sor; (void)head; (void)proto; (void)m; (void)pclk_hz; (void)is_10bpc; (void)prev_dsc;
    if (check_detach) {{
        assert(latch_waits == expected_latches && win_log_is_off(expected_addr));
        assert(!dev->heads[head].hw_active && !dev->heads[head].hw_detach_pending);
        check_detach = false;
    }}
    link_train_calls++;
    memset(out_plan, 0, sizeof(*out_plan));
    if (!mock_link_train_ok)
        return false;
    dev->dp_link_down_mask &= ~dpy_id;
    if (mock_link_train_dsc) {{
        out_plan->dsc_enabled = 1U;
        out_plan->dsc_ctrl_val = 0xd5c0U;
        out_plan->dsc_pps_ctrl_val = 0xd5c1U;
        out_plan->dsc_pps_head_val = 0xd5c2U;
        for (u32 i = 0; i < NVDISP_HEAD_DSC_PPS_DWORDS; i++)
            out_plan->pps[i] = 0x9900U + i;
        dev->dsc_teardown_sink_mask |= dpy_id;
    }} else {{
        dev->dsc_teardown_sink_mask &= ~dpy_id;
    }}
    return true;
}}

#define BIT(n) (1U << (n))
#define msleep(ms) ((void)(ms))
static bool ca_multi, ca_rgb8;
{extract_function(source, "static bool ca_use_rgb8(")}
{extract_function(source, "static int kms_validate_output_bpc_locked(")}
{kms_fail_macro(source)}
{extract_function(source, "static inline bool kms_dp_link_down_test(")}
{extract_function(source, "static inline void kms_dp_link_down_set(")}
{extract_function(source, "static bool kms_dp_is_disconnected(")}
{extract_function(source, "static void kms_dp_clear_disconnected(")}
{extract_function(source, "static void kms_dp_mark_sleep_restore(")}
{mark_fn}
{pending_fn}
{needs_quiesce_fn}
{detach_head_core(source, detach_window(source))}
{extract_function(source, "static u32 nvdisp_cursor_size_code(")}
{extract_function(source, "static void kms_hw_push_dsc_core(")}
{extract_function(source, "static void kms_hw_push_cursor_core(")}
{drain_fn}
{rollback_fn}
{extract_function(source, "static bool kms_audio_returns(")}
{quiesce_enable_fn}
{extract_function(source, "static bool ca_dp_route_matches(")}
{extract_function(source, "static u32 ca_possible_heads(")}
{extract_function(source, "static int ca_check_route(")}
{extract_function(source, "static int ca_secondary_tile(")}
{extract_block(source, "struct ca_boot_state {", "};")}
{extract_function(source, "static void ca_restore_boot(")}
{extract_function(source, "static bool kms_hdmi_hpd_pending(")}
#define is_power_of_2(n) ((n) && !((n) & ((n) - 1U)))
{extract_function(source, "static void kms_hdmi_unlock_aux(")}
{extract_function(source, "static void kms_hdmi_rollback_disable_locked(")}
{extract_function(source, "static int kms_enable_hdmi_gsp(")}
{extract_function(source, "static bool kms_hdmi_drain_pending_disable(")}
{extract_function(source, "static int nvdisp_win_resolve_src_rect(")}
{extract_function(source, "static bool kms_rearm_head_vblank_irq(")}
{commit_fn}
static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *d) {{ (void)d; }}
static void kms_virtual_set_period(struct nv_rs_kms_head_state *hs) {{ (void)hs; }}
static void kms_vblank_sem_start(struct nv_rs_kms_head_state *hs) {{ (void)hs; }}
{extract_function(source, "static int kms_finish_window_clear(")}
{extract_function(source, "static int kms_commit_head(")}

int main(void) {{
    struct nv_rs_kms_device dev;
    u8 bar0[0x70000];
    u32 pb = 0;
    struct nv_rs_kms_head_commit c;

    memset(&dev, 0, sizeof(dev));
    memset(bar0, 0, sizeof(bar0));
    dev.rm_disp_ready = true;
    dev.connector_probe_ok = true;
    dev.has_physical_connectors = true;
    dev.hw_channels_ready = true;
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.window_channel_class = 0xc67eU;
    dev.caps.max_sors = 4U;
    dev.disp_bar0 = bar0;
    dev.core_pb.cpu_va = &pb;

    /* 1. C21bw: Live C77D DSC head rejects 2,147,484 kHz with -EINVAL BEFORE detaching
     * active head or calling link training; 2,147,483 kHz passes cleanly! */
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_dpy_id = 0x2000U;
    memset(&c, 0, sizeof(c));
    c.head = 0U; c.enable = 1U; c.dpy_id = 0x2000U; c.connector_type = NV_RS_KMS_CONN_DP;
    c.mode.pixel_clock_khz = 2147484U; c.mode.hdisplay = 3840U; c.mode.htotal = 4000U;
    c.mode.vdisplay = 2160U; c.mode.vtotal = 2222U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EINVAL);
    assert(dev.heads[0].hw_active && dev.heads[0].hw_dsc_enabled && dev.heads[0].hw_dpy_id == 0x2000U);
    assert(detach_kickoff_calls == 0U && link_train_calls == 0U);
    assert(pwr_on_calls == 0U && pwr_off_calls == 0U);

    c.mode.pixel_clock_khz = 2147483U;
    mock_link_train_dsc = true;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(dev.heads[0].hw_active && dev.heads[0].hw_dsc_enabled && link_train_calls == 1U);

    /* 2. C21bn: Core pushbuffer reservation failure (-EBUSY) MUST NOT power on monitor! */
    memset(&dev.heads[1], 0, sizeof(dev.heads[1]));
    u32 pwr_on_before = pwr_on_calls;
    mock_make_room_ok = false;
    c.head = 1U; c.dpy_id = 0x0800U; c.mode.pixel_clock_khz = 148500U;
    mock_link_train_dsc = false;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    assert(pwr_on_calls == pwr_on_before);
    mock_make_room_ok = true;

    /* 3. C21b0: Rebind from inactive Head 0 (holding pending cleanup on 0x2000 and 0x4000) to Head 1:
     * failed link training preserves Head 0's cleanup ownership; successful rebind retires ONLY 0x2000! */
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    memset(&dev.heads[1], 0, sizeof(dev.heads[1]));
    dev.heads[0].hw_dpy_id = 0x2000U;
    dev.heads[0].hw_disable_cleanup_pending = true;
    dev.heads[0].hw_pending_cleanup_dpy_mask = 0x2000U | 0x4000U;
    dev.dsc_teardown_sink_mask = 0x2000U | 0x4000U;
    mock_link_train_ok = false;
    mock_teardown_ok = false;
    c.head = 1U; c.enable = 1U; c.dpy_id = 0x2000U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    assert(dev.heads[0].hw_dpy_id == 0x2000U && dev.heads[0].hw_disable_cleanup_pending);
    assert(dev.heads[0].hw_pending_cleanup_dpy_mask == (0x2000U | 0x4000U));

    mock_link_train_ok = true;
    mock_teardown_ok = true;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(dev.heads[0].hw_dpy_id == 0U && !dev.heads[0].hw_disable_cleanup_pending);
    assert(dev.heads[0].hw_pending_cleanup_dpy_mask == 0x4000U); /* ONLY handed-off 0x2000 retired! */

    /* 4. Arch Minor: Active Head 0 on B (0x0800) holding stale retry bit for A (0x2000);
     * Head 1 starts DSC on A (0x2000) -> clears Head 0's retry bit A WITHOUT detaching B,
     * and disabling Head 0 NEVER tears down Head 1's live DSC on A! */
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    memset(&dev.heads[1], 0, sizeof(dev.heads[1]));
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x0800U;
    dev.heads[0].hw_pending_cleanup_dpy_mask = 0x2000U;
    dev.dsc_teardown_sink_mask = 0x2000U;
    mock_link_train_ok = true;
    mock_link_train_dsc = true;
    c.head = 1U; c.enable = 1U; c.dpy_id = 0x2000U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x0800U);
    assert(dev.heads[0].hw_pending_cleanup_dpy_mask == 0U);
    assert(dev.heads[1].hw_active && dev.heads[1].hw_dsc_enabled && dev.heads[1].hw_dpy_id == 0x2000U);

    /* Even if a stale bit were present on Head 0, disabling Head 0 skips tearing down Head 1's live A! */
    dev.heads[0].hw_pending_cleanup_dpy_mask = 0x2000U;
    u32 td_before = teardown_calls;
    c.head = 0U; c.enable = 0U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(teardown_calls == td_before && (dev.dsc_teardown_sink_mask & 0x2000U) != 0U);
    assert(dev.heads[0].hw_pending_cleanup_dpy_mask == 0U);

    /* 5. Head 0 moves from A to B while A's DSC cleanup still fails: B is not blocked, and
     * disabling B finishes A's cleanup once it can succeed. */
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    memset(&dev.heads[1], 0, sizeof(dev.heads[1]));
    dev.dsc_teardown_sink_mask = 0x2000U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_dpy_id = 0x2000U;
    mock_teardown_ok = false;
    u32 lw_before = latch_waits;
    td_before = teardown_calls;
    c.head = 0U; c.enable = 0U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    assert(latch_waits == lw_before + 1U && teardown_calls == td_before + 1U);
    /* A retry of the failed sink cleanup must not detach the head again. */
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    assert(latch_waits == lw_before + 1U && teardown_calls == td_before + 2U);
    mock_link_train_ok = true;
    mock_link_train_dsc = false;
    c.head = 0U; c.enable = 1U; c.dpy_id = 0x0800U; c.mode.pixel_clock_khz = 148500U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x0800U);
    assert((dev.heads[0].hw_pending_cleanup_dpy_mask & 0x2000U) != 0U);
    mock_teardown_ok = true;
    c.head = 0U; c.enable = 0U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(dev.heads[0].hw_pending_cleanup_dpy_mask == 0U && dev.dsc_teardown_sink_mask == 0U);

    /* 6. A modeset never sends SET_MONITOR_POWER, as stock: an OFF at detach would outlive it. */
    assert(pwr_on_calls == 0U && pwr_off_calls == 0U);
    u32 ko_before;

    /* 7. Major C4IM5: kms_validate_mode_locked rejecting unavailable DSC aborts
     * kms_hw_commit_head BEFORE quiescing/detaching an active head! */
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_dpy_id = 0x2000U;
    ko_before = detach_kickoff_calls;
    u32 lt_before = link_train_calls;
    mock_validate_mode_rc = -EINVAL;
    c.head = 0U; c.enable = 1U; c.dpy_id = 0x2000U; c.mode.pixel_clock_khz = 1188000U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EINVAL);
    assert(detach_kickoff_calls == ko_before && link_train_calls == lt_before);
    assert(dev.heads[0].hw_active && dev.heads[0].hw_dsc_enabled && dev.heads[0].hw_dpy_id == 0x2000U);
    mock_validate_mode_rc = 0;

    /* An active head that loses its primary framebuffer turns its window off (stock EvoFlipC3Common),
     * on a modeset and on the fast path, through a ContextDma or (C97E+) a surface address. */
    {{
        static const u32 win_class[] = {{ 0xc37eU, 0xc67eU, 0xc97eU, 0xca7eU }};
        /* offset 0 is a valid video memory address */
        struct nv_rs_kms_mem_entry fb_entry = {{
            .mem = {{ .size = 1920ULL * 1080ULL * 4ULL, .is_vidmem = 1U, .vram_offset = 0U, .rm_ctxdma_handle = 0x1234U }},
            .scanout_vram_valid = 1U,
        }};
        struct nv_rs_kms_memory *fb = &fb_entry.mem;
        u32 i, trained;

        for (i = 0; i < sizeof(win_class) / sizeof(win_class[0]); i++) {{
            bool addr = win_class[i] >= 0xc97eU;
            u32 step;

            memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
            dev.caps.window_channel_class = win_class[i];
            dev.win_ready[0] = true;
            dev.win_pb[0].cpu_va = &pb;
            win_pb_watch = &dev.win_pb[0];
            win_ctrl_watch = bar0 + 0x10000U;
            c.head = 0U; c.enable = 1U;
            /* modeset without, 8 bpc flip, without, 10 bpc flip (the depth stays, SD-1964c), without,
             * 10 bpc flip, without: losing the framebuffer or getting it back is no modeset of its own */
            for (step = 0; step < 7U; step++) {{
                bool shown = (step & 1U) != 0U;
                u32 kicks_before = win_kickoffs;

                c.primary_mem = shown ? fb : NULL;
                c.fb_width = shown ? 1920U : 0U;
                c.fb_height = shown ? 1080U : 0U;
                c.fb_pitch = shown ? 1920U * 4U : 0U;
                c.fb_format = !shown ? 0U : step == 1U ? 8U : 10U;
                win_log_n = 0U;
                trained = link_train_calls;
                assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
                assert(win_kickoffs == kicks_before + 1U);
                assert(link_train_calls - trained == (step == 0U));
                assert(!dev.heads[0].hw_10bpc);
                assert(!dev.heads[0].hw_hdmi.bpc && !dev.heads[0].hw_hdmi.frl_rate);
                assert(win_log_n != 0U && win_log[win_log_n - 1U].m == NVDISP_WIN_UPDATE &&
                       win_log[win_log_n - 1U].d == 1U && win_kick_put == win_log[win_log_n - 1U].put);
                if (shown)
                    continue;
                assert(win_log_is_off(addr));
            }}
            /* The window is off: a cursor change goes to the core alone, even when the window ring is full. */
            {{
                struct nv_rs_kms_memory cur = {{ .handle_id = 7U }};
                void *wait_ctrl = NULL;
                u32 wait_put = 0U;

                win_log_n = 0U;
                mock_win_room_ok = false;
                dev.heads[0].hw_win_off_unconfirmed = false; /* as kms_commit_head() after its wait */
                c.cursor_mem = &cur;
                assert(kms_hw_commit_head(&dev, &c, &wait_ctrl, &wait_put) == 0);
                assert(dev.heads[0].hw_cursor_handle_id == 7U);
                c.cursor_mem = NULL;
                assert(kms_hw_commit_head(&dev, &c, &wait_ctrl, &wait_put) == 0);
                assert(dev.heads[0].hw_cursor_handle_id == 0U);
                assert(win_log_n == 0U && !wait_ctrl);
                mock_win_room_ok = true;
            }}
            /* Video memory without a resolved address is refused before anything is sent. */
            if (addr) {{
                u32 kicks = kick_log_n = 0U, core_put = dev.core_put;

                c.primary_mem = fb;
                c.fb_width = 1920U;
                c.fb_height = 1080U;
                c.fb_pitch = 1920U * 4U;
                fb_entry.scanout_vram_valid = 0U;
                win_log_n = 0U;
                assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
                assert(win_log_n == 0U && kick_log_n == kicks && dev.core_put == core_put);
                fb_entry.scanout_vram_valid = 1U;
                c.primary_mem = NULL;
                c.fb_width = c.fb_height = c.fb_pitch = 0U;
            }}
            /* Losing the supported connector mask cannot confirm a clear or
             * a disable while the hardware head is still scanning out. */
            dev.has_physical_connectors = false;
            assert(dev.heads[0].hw_active);
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
            c.enable = 0U;
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
            dev.has_physical_connectors = true;
            /* A disable and a modeset without a framebuffer leave the window off. */
            c.enable = 0U;
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            c.enable = 1U;
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0 && win_log_n == 0U);

            /* No room when the window has to go off: the commit fails before anything is sent, and the next one
             * sends it. kms_commit_head() then waits until the armed surface is gone, for a bounded time. */
            for (step = 0; step < 3U; step++) {{
                u32 iso0 = addr ? NVDISP_WIN_SET_SURF_LO_ISO0 : NVDISP_WIN_SET_CTX_DMA_ISO0;

                armed_reg = bar0 + 0x10000U + NVDISP_WIN_ARMED + iso0;
                armed_until = 0xffffffffU;
                poll_sleeps = 0U;
                dev.num_heads = 4U;
                c.primary_mem = fb; c.fb_width = 1920U; c.fb_height = 1080U; c.fb_pitch = 1920U * 4U; c.fb_format = 10U;
                assert(kms_commit_head(&dev, &c) == 0 && poll_sleeps == 0U); /* a flip does not wait */
                c.primary_mem = NULL; c.fb_width = 0U; c.fb_height = 0U; c.fb_pitch = 0U; c.fb_format = 0U;
                win_log_n = 0U;
                mock_win_room_ok = false;
                assert(kms_commit_head(&dev, &c) == -EBUSY && win_log_n == 0U && poll_sleeps == 0U);
                mock_win_room_ok = true;
                if (step == 0U) {{ /* latches after three polls */
                    armed_until = 3U;
                    assert(kms_commit_head(&dev, &c) == 0 && poll_sleeps == 3U);
                }} else if (step == 1U) {{ /* consumed, but never latches */
                    assert(kms_commit_head(&dev, &c) == -ETIMEDOUT && poll_sleeps == 500U);
                }} else {{ /* the ring is stuck: not even consumed */
                    mock_idle_ok = false;
                    assert(kms_commit_head(&dev, &c) == -ETIMEDOUT && poll_sleeps == 0U);
                    mock_idle_ok = true;
                }}
                assert(win_log_n == 3U);
                /* The methods stay in the ring after a timeout, so they are not sent again. But the next commit waits
                 * for them again, and succeeds only once the surface is gone. */
                if (step != 0U) {{
                    poll_sleeps = 0U;
                    const u32 before_retry = dev.core_put;
                    c.cursor_mem = fb;
                    c.cursor_w = 64U;
                    assert(kms_commit_head(&dev, &c) == -ETIMEDOUT && win_log_n == 3U && poll_sleeps == 500U);
                    assert(dev.core_put == before_retry && !dev.heads[0].hw_cursor_w);
                    poll_sleeps = 0U;
                    armed_until = 2U;
                    assert(kms_commit_head(&dev, &c) == 0 && win_log_n == 3U && poll_sleeps == 2U);
                    assert(dev.heads[0].hw_cursor_w == 64U);
                    c.cursor_mem = NULL;
                    c.cursor_w = 0U;
                }}
                armed_until = 0xffffffffU;
                poll_sleeps = 0U;
                assert(kms_commit_head(&dev, &c) == 0 && win_log_n == 3U && poll_sleeps == 0U);
            }}
            /* The wait runs without the commit lock: it confirms nothing about what was sent meanwhile. */
            armed_until = 0U;
            dev.heads[0].hw_win_off = false;
            newer_put = &dev.win_put[0];
            assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_win_off_unconfirmed);
            newer_put = NULL;
            assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_win_off_unconfirmed);

            /* A disable turns the window off before the core detaches the head, and leaves the window its owner. */
            for (step = 0; step < 5U; step++) {{
                const u32 win_owner = NVDISP_CORE_WIN_SET_CTRL_BASE / 4U;
                const u32 display_id = (NVDISP_CORE_HEAD_BASE + NVDISP_HEAD_SET_DISPLAY_ID0) / 4U;
                struct nv_rs_kms_head_state *hs = &dev.heads[0];

                core_pb_watch = &dev.core_pb;
                c.enable = 1U; c.primary_mem = fb; c.fb_width = 1920U; c.fb_height = 1080U; c.fb_pitch = 1920U * 4U; c.fb_format = 10U;
                assert(kms_commit_head(&dev, &c) == 0 && !hs->hw_win_off && !hs->hw_win_off_unconfirmed);
                c.enable = 0U;
                clear_logs();
                if (step == 0U) {{ /* latches after three polls */
                    armed_until = 3U;
                    assert(kms_commit_head(&dev, &c) == 0 && poll_sleeps == 3U && warnings == 0U);
                }} else if (step == 1U) {{ /* never latches: a warning, and the head is detached all the same */
                    armed_until = 0xffffffffU;
                    assert(kms_commit_head(&dev, &c) == 0 && poll_sleeps == 500U && warnings == 1U);
                    assert(hs->hw_win_off_unconfirmed);
                }} else if (step == 2U) {{ /* both rings are stuck: the core decides the result */
                    mock_idle_ok = false;
                    assert(kms_commit_head(&dev, &c) == -ETIMEDOUT && warnings == 1U);
                    mock_idle_ok = true;
                }} else if (step == 3U) {{ /* a full core ring does not keep the window on */
                    armed_until = 0U;
                    mock_core_room_ok = false;
                    assert(kms_commit_head(&dev, &c) == -EBUSY && win_log_is_off(addr));
                    assert(kick_log_n == 1U && core_log[display_id].n == 0U);
                    mock_core_room_ok = true;
                }} else {{ /* no room in the window ring */
                    mock_win_room_ok = false;
                    assert(kms_commit_head(&dev, &c) == 0 && win_log_n == 0U && warnings == 1U);
                    assert(!hs->hw_win_off && core_log[display_id].n == 1U);
                    mock_win_room_ok = true;
                }}
                if (step < 3U) {{
                    assert(win_log_is_off(addr));
                    assert(kick_log_n == 2U && kick_log[0] == bar0 + 0x10000U && kick_log[1] == bar0);
                    assert(core_log[display_id].n == 1U && core_log[display_id].d == 0U);
                }}
                assert(core_log[win_owner].n == 0U);
                /* The next disable sends what is missing, and waits for the window until it is off. */
                armed_until = 2U;
                poll_sleeps = 0U;
                assert(kms_commit_head(&dev, &c) == 0 && win_log_is_off(addr));
                assert(poll_sleeps == (step == 0U || step == 3U ? 0U : 2U));
                assert(hs->hw_win_off && !hs->hw_win_off_unconfirmed && core_log[win_owner].n == 0U);
            }}
            /* A head whose first enable failed has no display yet, but its window can hold an older surface. */
            memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
            c.enable = 1U;
            mock_link_train_ok = false;
            clear_logs();
            assert(kms_commit_head(&dev, &c) == -EIO && win_log_n == 0U && dev.heads[0].hw_dpy_id == 0U);
            mock_link_train_ok = true;
            c.enable = 0U;
            assert(kms_commit_head(&dev, &c) == 0 && win_log_is_off(addr));
            assert(core_log[NVDISP_CORE_WIN_SET_CTRL_BASE / 4U].n == 0U);
            /* A modeset that detaches a DSC head first: with a surface the reserved space is enough for the window-off
             * and the flip, without one the window is not turned off twice. */
            for (step = 0; step < 2U; step++) {{
                c.enable = 1U; c.primary_mem = fb; c.fb_width = 1920U; c.fb_height = 1080U; c.fb_pitch = 1920U * 4U; c.fb_format = 10U;
                assert(kms_commit_head(&dev, &c) == 0);
                dev.heads[0].hw_dsc_enabled = true;
                dev.heads[0].hw_mode.hdisplay++;
                if (step != 0U) {{
                    c.primary_mem = NULL; c.fb_width = 0U; c.fb_height = 0U; c.fb_pitch = 0U; c.fb_format = 0U;
                }}
                clear_logs();
                assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_win_off_unconfirmed);
                assert(dev.heads[0].hw_win_off == (step != 0U));
                assert(step != 0U ? win_log_is_off(addr) : win_log_n == 3U + 11U);
            }}
            /* The takeover of a firmware head leaves the firmware's surface alone and takes the window's owner. */
            memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
            dev.ca_boot_dpy = 0x2000U;
            c.enable = 0U;
            clear_logs();
            assert(kms_commit_head(&dev, &c) == 0 && win_log_n == 0U && !dev.heads[0].hw_win_off);
            assert(core_log[NVDISP_CORE_WIN_SET_CTRL_BASE / 4U].n == 1U &&
                   core_log[NVDISP_CORE_WIN_SET_CTRL_BASE / 4U].d == 0x0fU);
            /* After a mode of this driver its window shows our surface: the next mode set turns it off before the link
             * training, also when that fails. */
            memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
            c.enable = 1U; c.primary_mem = fb; c.fb_width = 1920U; c.fb_height = 1080U; c.fb_pitch = 1920U * 4U; c.fb_format = 10U;
            assert(kms_commit_head(&dev, &c) == 0);
            c.audio_eld_len = 20U;
            mock_link_train_ok = false;
            /* Only the audio of this display stays for the mode set, and it goes when that fails: 0 and 1 at the link
             * training, 2 at the detach, whose update never latches. */
            for (step = 0; step < 3U; step++) {{
                if (step != 0U) {{
                    mock_link_train_ok = true;
                    assert(kms_commit_head(&dev, &c) == 0);
                    mock_link_train_ok = false;
                }}
                dev.heads[0].hw_audio_active = true;
                dev.heads[0].hw_audio_dpy_id = step == 1U ? 0x0800U : c.dpy_id;
                audio_preserved = false;
                dev.heads[0].hw_mode.hdisplay++; /* a new format alone is no modeset (SD-1964c) */
                clear_logs();
                expected_addr = addr;
                expected_latches = latch_waits + 1U;
                check_detach = step != 2U;
                mock_latch_ok = step != 2U;
                assert(kms_commit_head(&dev, &c) == (step == 2U ? -ETIMEDOUT : -EIO) && !check_detach);
                assert(audio_preserved == (step != 1U));
                assert(!dev.heads[0].hw_audio_active && dev.heads[0].hw_audio_cleanup_mask == 0U);
                mock_latch_ok = true;
            }}
            c.audio_eld_len = 0U;
            assert(core_log[NVDISP_CORE_WIN_SET_CTRL_BASE / 4U].n == 0U);
            mock_link_train_ok = true;
            for (step = 0; step < 2U; step++) {{ /* and once it is off, it stays ours */
                c.enable = 0U;
                clear_logs();
                assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_win_off && win_log_n == 0U);
                assert(core_log[NVDISP_CORE_WIN_SET_CTRL_BASE / 4U].n == 0U);
            }}
            dev.ca_boot_dpy = 0U;
            c.enable = 1U; c.primary_mem = NULL; c.fb_width = 0U; c.fb_height = 0U; c.fb_pitch = 0U; c.fb_format = 0U;
            armed_reg = NULL;
        }}
        /* a head without a window channel has nothing to turn off */
        dev.win_ready[0] = false;
        dev.heads[0].hw_win_off = false;
        win_log_n = 0U;
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0 && win_log_n == 0U);
    }}

    /* Head 0 on SOR 2 is left with its display by a timed-out disable or a failed link training. Its later detach
     * clears the SOR (stock nvEvoDetachConnector), also when head 1 has another SOR, but not when it has taken this
     * one. */
    for (u32 step = 0; step < 6U; step++) {{
        const u32 sor = (NVDISP_CORE_SOR_SET_CTRL_BASE + 2U * 0x20U) / 4U;
        const u32 display_id = (NVDISP_CORE_HEAD_BASE + NVDISP_HEAD_SET_DISPLAY_ID0) / 4U;
        bool training = (step & 1U) != 0U, successor = step >= 2U && step < 4U;

        memset(&dev.heads[0], 0, 2U * sizeof(dev.heads[0]));
        c.head = 0U; c.enable = 1U; c.dpy_id = 0x2000U; c.sor_index = 2U;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_sor == 2U);
        if (training) {{
            dev.heads[0].hw_mode.hdisplay++;
            mock_link_train_ok = false;
            assert(kms_commit_head(&dev, &c) == -EIO);
            mock_link_train_ok = true;
        }} else {{
            c.enable = 0U;
            mock_idle_ok = false;
            assert(kms_commit_head(&dev, &c) == -ETIMEDOUT);
            mock_idle_ok = true;
        }}
        assert(dev.heads[0].hw_dpy_id == 0x2000U);
        if (step >= 2U) {{
            c.head = 1U; c.enable = 1U; c.dpy_id = 0x0800U; c.sor_index = successor ? 2U : 1U;
            assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_sor == c.sor_index);
        }}
        clear_logs();
        c.head = 0U; c.enable = 0U;
        assert(kms_commit_head(&dev, &c) == 0);
        assert(core_log[display_id].n == 1U && core_log[sor].n == (successor ? 0U : 1U));
        assert(core_log[(NVDISP_CORE_SOR_SET_CTRL_BASE - 0x20U) / 4U].n == 0U); /* no SOR is not SOR -1 */
        if (successor) {{
            c.head = 1U;
            assert(kms_commit_head(&dev, &c) == 0);
        }}
        assert(core_log[sor].n == 1U && core_log[sor].d == 0U);
    }}

    /* HDMI packets follow the Core update of each modeset; a flip sends none. */
    assert(!hdmi_packet_calls);
    dev.h_client = 1U;
    dev.caps.is_gsp_rm = true;
    c.connector_type = NV_RS_KMS_CONN_HDMI;
    c.hdmi_modeset = 1U;
    c.audio_eld_len = 0U;
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    c.enable = 1U;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL) && hdmi_packet_calls == 1U && core_idle_waits == 1U);
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL) && hdmi_packet_calls == 1U && core_idle_waits == 1U);

    /* #2294: a single HDMI modeset with audio (TU117M: C57D core, display 0x2000) starts the audio controls
     * once, after the Core UPDATE is kicked off and the channel is idle. RM answers the unmute with 0x1f while
     * no head has the display ID yet. No later commit is needed, and an unchanged flip sends nothing. */
    {{
        u32 core_class = dev.caps.core_channel_class, win_class = dev.caps.window_channel_class;
        u32 dpy_id = c.dpy_id;

        dev.caps.core_channel_class = 0xc57dU;
        dev.caps.window_channel_class = 0xc57eU;
        c.dpy_id = 0x2000U;
        c.audio_eld_len = 20U;
        memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
        core_ctrl_watch = dev.disp_bar0;
        clear_logs();
        core_idle_waits = hdmi_packet_calls = audio_enable_calls = audio_enable_idle_waits = 0U;
        assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
        assert(core_idle_waits == 1U && core_idle_updates == 1U && core_idle_kicks == 1U);
        assert(audio_enable_calls == 1U && audio_enable_idle_waits == 1U && hdmi_packet_calls == 1U);
        dev.heads[0].hw_audio_active = true;
        dev.heads[0].hw_audio_dpy_id = c.dpy_id;
        dev.heads[0].hw_audio_eld_len = c.audio_eld_len;
        audio_disable_calls = 0U;
        assert(!kms_hw_commit_head(&dev, &c, NULL, NULL) && core_idle_waits == 1U);
        assert(audio_enable_calls == 1U && !audio_disable_calls);
        dev.caps.core_channel_class = core_class;
        dev.caps.window_channel_class = win_class;
        c.dpy_id = dpy_id;
    }}

    /* DP modeset with audio on GSP-RM waits for Core idle before enabling audio (no HDMI packets);
     * DP modeset without audio, fast flips, and pre-GSP commits skip the Core-idle wait. */
    c.connector_type = NV_RS_KMS_CONN_DP;
    c.audio_eld_len = 0U;
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL) && core_idle_waits == 1U && hdmi_packet_calls == 1U);

    c.audio_eld_len = 20U;
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    audio_enable_calls = 0U;
    audio_enable_idle_waits = 0U;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert(core_idle_waits == 2U && hdmi_packet_calls == 1U);
    assert(audio_enable_calls == 1U && audio_enable_idle_waits == 2U);

    /* Fast flip on the same DP head with unchanged ELD does not re-wait for Core idle. */
    dev.heads[0].hw_audio_active = true;
    dev.heads[0].hw_audio_dpy_id = c.dpy_id;
    dev.heads[0].hw_audio_eld_len = c.audio_eld_len;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL) && core_idle_waits == 2U);

    /* Pre-GSP DP modeset with audio does not issue GSP Core-idle RPCs. */
    dev.caps.is_gsp_rm = false;
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL) && core_idle_waits == 2U);

    /* vblank_irq_armed tracks rearm_vblank_intr: false -> false on failure,
     * false -> true on 0, and clears stale true -> false on -EBUSY / -ENODEV. */
    dev.rm_open = true;
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.heads[0].vblank_irq_slot = 0;
    dev.heads[0].vblank_irq_armed = false;
    mock_rearm_vblank_rc = -ENODEV;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(!dev.heads[0].vblank_irq_armed);

    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.heads[0].vblank_irq_slot = 0;
    dev.heads[0].vblank_irq_armed = false;
    mock_rearm_vblank_rc = 0;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(dev.heads[0].vblank_irq_armed);

    /* Re-modeset with storm failure (-EBUSY) clears armed true -> false. */
    c.mode.pixel_clock_khz += 1000U;
    mock_rearm_vblank_rc = -EBUSY;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(!dev.heads[0].vblank_irq_armed);

    /* Stale true before modeset is also cleared on -ENODEV. */
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.heads[0].vblank_irq_slot = 0;
    dev.heads[0].vblank_irq_armed = true;
    mock_rearm_vblank_rc = -ENODEV;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(!dev.heads[0].vblank_irq_armed);
    dev.rm_open = false;
    c.mode.pixel_clock_khz -= 1000U;

    win_pb_watch = NULL;
    dev.caps.is_gsp_rm = true;
    c.connector_type = NV_RS_KMS_CONN_HDMI;
    c.audio_eld_len = 0U;
    hdmi_enable_calls = hdmi_packet_calls = core_idle_waits = 0U;
    hdmi_disable_calls = frl_calls = 0U;
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    /* Same XB30 surface, mode and display ID. The effective wire depth
     * changes from TMDS to FRL, then a later probe loses the EDID. */
    c.enable = 1U; c.hdmi_modeset = 1U;
    c.fb_format = 10; c.mode.pixel_clock_khz = 497750;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert(hdmi_enable_calls == 1 && !frl_calls && !trained_rate && hdmi_packet_calls == 1U);
    assert(!dev.heads[0].hw_10bpc && dev.heads[0].hw_hdmi.bpc == 8);
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert(hdmi_enable_calls == 1 && hdmi_packet_calls == 1U && core_idle_waits == 1U);
    hdmi_depth = 10;
    frl_fault = disable_fault = true;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    assert(!dev.heads[0].hw_active && hdmi_enable_calls == 2 && trained_rate == 3);
    assert(frl_calls == 1 && hdmi_disable_calls == 1 && !hdmi_aux);
    assert(dev.hdmi_pending_disable_mask == c.dpy_id);
    /* A flip queued before that failure cannot retrain the inactive head. */
    frl_fault = false;
    c.hdmi_modeset = 0;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EINVAL);
    assert(hdmi_enable_calls == 2 && frl_calls == 1 && !dev.heads[0].hw_active);
    /* A failed rollback stays pending until RM confirms the disable. */
    assert(kms_hdmi_drain_pending_disable(&dev, c.dpy_id) && hdmi_disable_calls == 1);
    assert(!kms_hdmi_drain_pending_disable(&dev, 0));
    assert(hdmi_disable_calls == 2 && dev.hdmi_pending_disable_mask == c.dpy_id && !hdmi_aux);
    disable_fault = false;
    assert(kms_hdmi_drain_pending_disable(&dev, 0));
    assert(hdmi_disable_calls == 3 && !dev.hdmi_pending_disable_mask && !hdmi_aux);
    c.hdmi_modeset = 1;
    trained_rate = 0;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert(hdmi_enable_calls == 3 && frl_calls == 2 && trained_rate == 3 && !hdmi_aux);
    assert(dev.heads[0].hw_10bpc && dev.heads[0].hw_hdmi.bpc == 10 && dev.heads[0].hw_hdmi.frl_rate == 3);
    c.hdmi_modeset = 0;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert(hdmi_enable_calls == 3 && frl_calls == 2);
    mock_validate_mode_rc = -EINVAL;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EINVAL);
    assert(hdmi_enable_calls == 3 && frl_calls == 2);

    /* A hotplug can arrive inside a sleeping RM call, even with the
     * probe lock held. Do not send the Core update to the new sink. */
    mock_validate_mode_rc = 0;
    c.hdmi_modeset = 1;
    hdmi_depth = 8;
    enable_hpd = c.dpy_id;
    pwr_on_before = pwr_on_calls;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    assert(hdmi_enable_calls == 4 && hdmi_disable_calls == 4 && frl_calls == 2);
    assert(!hdmi_aux && !dev.hdmi_pending_disable_mask);
    assert(!dev.heads[0].hw_active && pwr_on_calls == pwr_on_before);
    u32 put = dev.core_put;
    dev.hdmi_changed = enable_hpd = trained_rate = 0;
    hdmi_depth = 10;
    train_hpd = c.dpy_id;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    assert(hdmi_enable_calls == 5 && hdmi_disable_calls == 5 && frl_calls == 3);
    assert(!hdmi_aux && !dev.hdmi_pending_disable_mask);
    assert(trained_rate == 3 && !dev.heads[0].hw_active && dev.core_put == put);
    assert(pwr_on_calls == pwr_on_before);
    dev.hdmi_changed = train_hpd = 0;
    enable_hpd = train_hpd = c.dpy_id << 1;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert(hdmi_enable_calls == 6 && hdmi_disable_calls == 5 && frl_calls == 4);
    assert(dev.hdmi_changed == enable_hpd && !hdmi_aux);
    assert(dev.heads[0].hw_active && dev.core_put != put);

    /* Direct DMA-only commits on pre-C9 Windows still send UPDATE
     * without address methods. DRM rejects these imports at plane check. */
    struct nv_rs_kms_mem_entry entry = {{
        .mem = {{ .size = 0x1000ULL + 10240ULL * 1440ULL }},
        .scanout_vram_valid = 1
    }};
    dev.win_ready[0] = true;
    dev.win_pb[0].cpu_va = &pb;
    c.fb_width = 2560; c.fb_height = 1440;
    c.fb_pitch = 10240;
    win_pb_watch = &dev.win_pb[0];
    dev.caps.window_channel_class = 0xc67eU;
    c.primary_mem = NULL;
    c.primary_dma_addr = 0x10000U;
    for (u32 valid = 0; valid <= 1; valid++) {{
        c.primary_dma_valid = valid;
        clear_logs();
        assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
        for (u32 i = 0; i < win_log_n; i++) {{
            assert(win_log[i].m != NVDISP_WIN_SET_CTX_DMA_ISO0 && win_log[i].m != NVDISP_WIN_SET_OFFSET_ISO0);
            assert(win_log[i].m != NVDISP_WIN_SET_SURF_HI_ISO0 && win_log[i].m != NVDISP_WIN_SET_SURF_LO_ISO0);
        }}
        assert(win_log_n && win_log[win_log_n - 1].m == NVDISP_WIN_UPDATE &&
               win_log[win_log_n - 1].d == 1U && win_kick_put == win_log[win_log_n - 1].put);
    }}

    /* A native system-memory fallback needs a bound ContextDma even
     * with a valid DMA mapping. Dimensions alone are no backing either. */
    put = dev.core_put;
    u32 submitted = detach_kickoff_calls, before_win = dev.win_put[0];
    clear_logs();
    c.primary_mem = &entry.mem;
    c.primary_dma_valid = true;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    c.primary_dma_valid = false;
    c.primary_dma_addr = 0;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    c.primary_mem = NULL;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);

    /* C97E+ must reject an unusable address before submitting any work. */
    dev.caps.window_channel_class = 0xc97eU;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    c.primary_mem = &entry.mem;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    c.fb_offset = 0x1000U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    c.primary_dma_addr = 0x10000U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    c.primary_dma_valid = true;
    c.primary_dma_addr = ~0ULL - 0x7ffU; /* adding fb_offset would wrap to 0x800 */
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    c.fb_offset = 0;
    c.primary_dma_addr = 15U; /* aligns down to zero */
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    c.fb_offset = 0x1000U;
    assert(!win_log_n && !kick_log_n);
    assert(detach_kickoff_calls == submitted && dev.core_put == put && dev.win_put[0] == before_win);
    c.primary_dma_addr = 0;
    window_lo = 0;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert((window_lo & ~0xfU) == 0x1000U && (window_lo & 1U));

    entry.mem.is_vidmem = true;
    c.primary_dma_valid = false;
    c.fb_offset = 0;
    window_lo = 0;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert((window_lo & ~0x2U) == 0x5U);
    entry.mem.is_vidmem = false;
    c.fb_offset = 0x1000U;
    c.primary_dma_valid = true;
    c.primary_dma_addr = 0x10000U;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert(detach_kickoff_calls > submitted && dev.win_put[0] != before_win);
    dev.caps.window_channel_class = 0xc67eU;
    c.primary_dma_addr = 0;
    entry.mem.rm_ctxdma_handle = 0xabcU;
    assert(!kms_hw_commit_head(&dev, &c, NULL, NULL));
    assert(window_ctx == 0xabcU && window_offset == 0x10U);

    /* A same-output flip can sleep while reserving Window or cursor
     * space or updating audio. Only HPD on this display cancels it. */
    c.hdmi_modeset = 0;
    dev.caps.is_gsp_rm = true;
    win_pb_watch = hpd_pb = &dev.win_pb[0];
    dev.hdmi_changed = 0;
    changed_on_room = &dev.hdmi_changed;
    room_hpd = audio_hpd = c.dpy_id << 1;
    audio_enable_calls = audio_disable_calls = 0;
    c.audio_eld_len = 20;
    c.audio_max_freq = 3;
    put = dev.core_put;
    clear_logs();
    assert(!kms_commit_head(&dev, &c));
    assert(dev.hdmi_changed == room_hpd && win_log_n && win_kick_put == dev.win_put[0] && dev.core_put == put);
    assert(audio_enable_calls == 1 && !audio_disable_calls && dev.heads[0].hw_audio_active);
    audio_hpd = 0;
    c.audio_eld[1] ^= 1U;
    clear_logs();
    before_win = dev.win_put[0];
    u32 seq = dev.heads[0].flip_seq;
    dev.hdmi_changed = 0;
    room_hpd = c.dpy_id;
    assert(kms_commit_head(&dev, &c) == -ESTALE);
    assert(dev.hdmi_changed == c.dpy_id && !win_log_n && !kick_log_n);
    dev.hdmi_changed = 0;
    hpd_pb = &dev.core_pb;
    struct nv_rs_kms_memory image = {{ .handle_id = 7, .rm_ctxdma_handle = 0x77 }};
    c.cursor_mem = &image;
    c.cursor_w = c.cursor_h = 64;
    assert(kms_commit_head(&dev, &c) == -ESTALE);
    assert(dev.hdmi_changed == c.dpy_id && !dev.heads[0].hw_cursor_w);
    assert(audio_enable_calls == 1 && !audio_disable_calls);
    hpd_pb = NULL;
    dev.hdmi_changed = 0;
    audio_hpd = c.dpy_id;
    /* A stale refresh must withdraw the new ELD and mute the stream. */
    assert(kms_commit_head(&dev, &c) == -ESTALE);
    assert(audio_enable_calls == 2 && audio_disable_calls == 1 && !dev.heads[0].hw_audio_active);
    dev.hdmi_changed = 0;
    audio_partial = true;
    assert(kms_commit_head(&dev, &c) == -ESTALE);
    assert(audio_enable_calls == 3 && audio_disable_calls == 2 && !dev.heads[0].hw_audio_cleanup_mask);
    audio_partial = false;
    assert(dev.hdmi_changed == c.dpy_id && !win_log_n && !kick_log_n);
    assert(dev.core_put == put && dev.win_put[0] == before_win && dev.heads[0].flip_seq == seq);
    assert(!dev.heads[0].hw_cursor_handle_id);
    c.cursor_mem = NULL;
    c.audio_eld[1] ^= 1U;
    c.cursor_w = c.cursor_h = c.audio_eld_len = c.audio_max_freq = 0;
    dev.hdmi_changed = audio_hpd = 0;

    /* Clearing the primary Window preserves the active HDMI link and depth. */
    c.primary_mem = NULL;
    c.fb_width = c.fb_height = c.fb_offset = c.fb_pitch = 0;
    c.primary_dma_addr = 0;
    c.primary_dma_valid = false;
    assert(!kms_commit_head(&dev, &c));
    assert(win_log_n == 3 && !window_ctx && !window_offset);
    assert(dev.core_put == put && dev.heads[0].hw_hdmi.bpc == 10);
    assert(!kms_commit_head(&dev, &c) && win_log_n == 3);
    dev.hdmi.revoked = c.dpy_id;
    assert(kms_commit_head(&dev, &c) == -ESTALE && win_log_n == 3);

    dev.hdmi.revoked = 0;
    dev.rm_open = true;
    win_pb_watch = NULL;

    /* Every full modeset fits in what it reserved in the core ring: nvdisp_pb_push1() above asserts it for each method.
     * All core classes, with and without DSC and a cursor. The CA7D takeover adds the detach of the firmware head
     * (route 1) or the tile methods of a second head (route 2), and the dither control. */
    {{
        static const u32 core_class[] = {{ 0xc37dU, 0xc57dU, 0xc67dU, 0xc77dU, 0xc97dU, 0xca7dU }};
        struct nv_rs_kms_memory cur = {{ .handle_id = 7U, .is_vidmem = 1U, .vram_offset = 0x123456000ULL,
                                         .rm_ctxdma_handle = 0x77U }};
        const u32 boot_sor = 0x801U; /* DP_A, head 0 */
        u32 i, bits, k;

        core_pb_watch = &dev.core_pb;
        mock_link_train_ok = mock_teardown_ok = mock_idle_ok = true;
        memcpy(bar0 + NVDISP_CORE_SOR_SET_CTRL_BASE, &boot_sor, sizeof(boot_sor));
        for (i = 0; i < 8U; i++) {{
            u32 cls = core_class[i < 6U ? i : 5U], route = i < 6U ? 0U : i - 5U;

            for (bits = 0; bits < 8U; bits++) {{
                bool dsc = bits & 1U, cursor = bits & 2U, fb10 = bits & 4U;
                u32 has_dsc = cls != 0xc37dU ? 1U : 0U, pps_n = dsc ? has_dsc : 0U;
                u32 head = route == 1U ? 0U : 1U;
                u32 hbase = 0x2000U + head * (cls >= 0xc97dU ? 0x800U : 0x400U);

                memset(dev.heads, 0, sizeof(dev.heads));
                dev.dsc_teardown_sink_mask = dev.dsc_teardown_fec_mask = dev.dsc_teardown_fec_ready_mask = 0U;
                dev.caps.core_channel_class = cls;
                dev.ca_boot_dpy = route ? 0x2000U : 0U;
                ca_multi = ca_rgb8 = route != 0U;
                mock_link_train_dsc = dsc;
                memset(&c, 0, sizeof(c));
                c.head = head; c.enable = 1U; c.connector_type = NV_RS_KMS_CONN_DP;
                c.dpy_id = route == 2U ? 0x0800U : 0x2000U;
                c.sor_index = head;
                c.fb_format = fb10 ? 10U : 8U;
                c.mode = (struct nv_rs_kms_mode_timings){{ 148500U, 1920U, 2008U, 2052U, 2200U,
                                                          1080U, 1084U, 1089U, 1125U, 0U }};
                c.cursor_mem = cursor ? &cur : NULL;
                c.cursor_w = c.cursor_h = cursor ? 64U : 0U;
                if (route == 2U) {{ /* the takeover of the boot head comes first */
                    dev.heads[0].hw_active = true;
                    dev.heads[0].hw_dpy_id = dev.ca_boot_dpy;
                }}
                clear_logs();
                core_room = 0U;
                assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
                assert(core_log[NVDISP_CORE_UPDATE / 4U].n == (route == 1U ? 2U : 1U)); /* with the detach */
                assert(core_log[(hbase + 0x020U) / 4U].d == c.dpy_id); /* DISPLAY_ID(0) */

                /* DSC control and PPS as planned; Volta has no DSC methods, and without DSC no PPS words are sent */
                assert(core_sent(hbase + 0x2d4U /* DSC_CONTROL */, has_dsc, pps_n ? 0xd5c0U : 0U));
                assert(core_sent(hbase + 0x2d8U /* DSC_PPS_CONTROL */, has_dsc, pps_n ? 0xd5c1U : 0U));
                assert(core_sent(hbase + 0x2dcU /* DSC_PPS_HEAD */, pps_n, pps_n ? 0xd5c2U : 0U));
                for (k = 0; k < NVDISP_HEAD_DSC_PPS_DWORDS; k++)
                    assert(core_sent(hbase + 0x2e0U /* DSC_PPS_DATA0 */ + k * 4U, pps_n, pps_n ? 0x9900U + k : 0U));

                check_cursor_methods(hbase, cls, cursor, route == 1U ? 2U : 1U); /* with the detach */

                /* NVCA7D_HEAD_SET_DITHER_CONTROL: only with ca_rgb8, and on only for a 10 bpc framebuffer */
                assert(core_log[(hbase + 0x18U) / 4U].n == (route != 0U));
                assert(core_log[(hbase + 0x18U) / 4U].d == (route && fb10 ? 0x11U : 0U));
                assert(core_log[(hbase + 0x60U) / 4U].n == (route == 2U)); /* the second head's tile */

                /* A cursor change alone: a short Core update with its own reservation, and no modeset */
                c.cursor_mem = cursor ? NULL : &cur;
                c.cursor_w = c.cursor_h = cursor ? 0U : 64U;
                clear_logs();
                core_room = 0U;
                assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
                assert(core_log[NVDISP_CORE_UPDATE / 4U].n == 1U);
                assert(core_log[(hbase + 0x020U) / 4U].n == 0U);
                check_cursor_methods(hbase, cls, !cursor, 1U);
            }}
        }}
        core_pb_watch = NULL;
    }}
    /* Ring-space failure (-EBUSY) after DP link training cleared dp_link_down_mask on a
     * DPMS-OFF sink must re-arm dp_link_down_mask, restore sleep via rollback cleanup, and
     * retain a retry obligation when teardown fails. */
    {{
        struct nv_rs_kms_head_commit c;

        memset(&dev, 0, sizeof(dev));
        dev.rm_disp_ready = true;
        dev.connector_probe_ok = true;
        dev.has_physical_connectors = true;
        dev.hw_channels_ready = true;
        dev.caps.core_channel_class = 0xc77dU;
        dev.caps.window_channel_class = 0xc67eU;
        dev.caps.max_sors = 4U;
        dev.disp_bar0 = bar0;
        dev.core_pb.cpu_va = &pb;
        dev.dp_link_down_mask = 0x0800U;
        memset(&c, 0, sizeof(c));
        c.head = 0U;
        c.enable = 1U;
        c.dpy_id = 0x0800U;
        c.connector_type = NV_RS_KMS_CONN_DP;
        c.fb_format = 8U;
        c.mode.pixel_clock_khz = 148500U;
        c.mode.hdisplay = 1920U; c.mode.hsync_start = 2008U; c.mode.hsync_end = 2052U; c.mode.htotal = 2200U;
        c.mode.vdisplay = 1080U; c.mode.vsync_start = 1084U; c.mode.vsync_end = 1089U; c.mode.vtotal = 1125U;
        mock_make_room_ok = true;
        mock_core_room_ok = true;
        mock_link_train_ok = true;
        mock_link_train_dsc = false;
        mock_teardown_ok = true;
        mock_core_room_fail_ge = 400U;
        sleep_restored_mask = 0U;
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
        assert((dev.dp_link_down_mask & 0x0800U) != 0U);
        assert(sleep_restored_mask == 0x0800U);
        assert(dev.dsc_teardown_sleep_mask == 0U && dev.heads[0].hw_pending_cleanup_dpy_mask == 0U);

        /* Same abort when sleep restore fails: retains both sleep mask and head retry mask. */
        mock_teardown_ok = false;
        sleep_restored_mask = 0U;
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
        assert((dev.dp_link_down_mask & 0x0800U) != 0U);
        assert(sleep_restored_mask == 0U);
        assert((dev.dsc_teardown_sleep_mask & 0x0800U) != 0U);
        assert((dev.heads[0].hw_pending_cleanup_dpy_mask & 0x0800U) != 0U);
        mock_teardown_ok = true;
        mock_core_room_fail_ge = 0U;
    }}
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "commit_rebind_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", f"-I{MODESET_SOURCE.parent}", "-x", "c", "-", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "rebind_preserves_old_head_cleanup_until_handoff", cwd=tmp)

    def test_validate_mode_rejects_unavailable_dsc_before_commit(self):
        source = MODESET_SOURCE.read_text()
        defines = "\n".join(
            line for line in source.splitlines()
            if line.startswith((
                "#define NV_KMS_H_DISP_COMMON ",
                "#define NV0073_CMD_DP",
                "#define NV0073_DP_",
                "#define NV0073_DP2X_CMD_",
                "#define NV_ERR_BUSY_RETRY",
                "#define NV_ERR_TIMEOUT",
                "#define NV_DPCD_REV",
                "#define NV_DPCD_MAX_",
                "#define NV_DPCD_MAIN_",
                "#define NV_DPCD14_",
                "#define NV_DPCD20_",
                "#define NV0073_CMD_DFP",
                "#define NV0073_CMD_SYSTEM_GET_CONNECT",
                "#define KMS_DP_RX_CAPS_",
                "#define NVDISP_SOR_PROTO_",
            ))
        )
        structs = extract_block(
            source,
            "struct nv_rs_dp_dsc_mode {",
            "\tu32 pps[32];\n};",
        )
        funcs = [
            kms_fail_macro(source),
            extract_function(source, "static struct mutex *kms_dp_aux_mutex("),
            extract_function(source, "static void kms_dp_log_connect_state("),
            extract_function(source, "static int kms_dp_sink_index("),
            extract_function(source, "static void kms_dp_log_caps("),
            extract_function(source, "static void kms_dp_sink_make_fake("),
            extract_function(source, "static u32 kms_dp_sink_bump_obs_locked("),
            extract_function(source, "static u32 kms_dp_sink_begin_obs("),
            extract_function(source, "static inline bool kms_dp_link_down_test("),
            extract_function(source, "static bool kms_dp_sink_store_checked("),
            extract_function(source, "static void kms_dp_sink_store("),
            extract_function(source, "static void kms_dp_sink_load("),
            extract_function(source, "static inline bool kms_dp_aux_is_ack("),
            extract_function(source, "static inline bool kms_dp_aux_status_retryable("),
            extract_function(source, "static u32 kms_dp_aux_xfer_once_gsp("),
            extract_function(source, "static bool kms_dp_aux_transfer_gsp("),
            extract_function(source, "static int kms_dp_read_rx_uhbr_mask_gsp("),
            extract_function(source, "static bool kms_dp_load_asleep_live_sink("),
            extract_function(source, "static bool kms_dp_keep_live_caps_while_asleep("),
            extract_function(source, "static void kms_dp_refresh_sink_caps_locked("),
            extract_function(source, "static void kms_dp_refresh_sink_caps_gsp("),
            extract_function(source, "static bool kms_dp2x_uhbr_has_rate("),
            extract_function(source, "static bool kms_query_dp_caps_gsp("),
            extract_function(source, "static u64 kms_dp14_uncomp_cap_mbps("),
            extract_function(source, "static u64 kms_dp14_uncomp_cap_bps_margin("),
            extract_function(source, "static bool kms_dp_select_sst_rate("),
            extract_function(source, "static bool ca_use_rgb8("),
            extract_function(source, "static bool kms_has_physical_link("),
            extract_function(source, "static int kms_validate_mode_locked("),
            extract_function(source, "static int kms_validate_hdmi_output_locked("),
            extract_function(source, "static int kms_validate_output_bpc_locked("),
        ]
        funcs_code = "\n\n".join(funcs)
        harness = f"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define U32_MAX 0xffffffffU
static void pr_info(const char *fmt, ...) {{ (void)fmt; }}
static void pr_warn(const char *fmt, ...) {{ (void)fmt; }}
#define pr_warn_ratelimited pr_info
#define ktime_get_boottime_ns() 0ULL
struct mutex {{ bool held; }};
static void mutex_lock(struct mutex *m) {{ assert(!m->held); m->held = true; }}
static void mutex_unlock(struct mutex *m) {{ assert(m->held); m->held = false; }}
#define lockdep_assert_held(m) assert((m)->held)
#define __ffs(x) ((u32)__builtin_ctz(x))
static struct mutex nv_rs_dp_sink_lock;
#define GFP_KERNEL 0
/* Production KAPI connector values from nv_rs_kms_abi.h (DP=1, HDMI=2, eDP=3). */
#define NV_RS_KMS_CONN_DP    1U
#define NV_RS_KMS_CONN_HDMI  2U
#define NV_RS_KMS_CONN_EDP   3U
#define msleep(ms) ((void)(ms))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define atomic_read(p) (*(p))
#include "dp_sink_caps.h"
static inline u64 div_u64(u64 n, u32 d) {{ return n / d; }}
static inline void *kzalloc(size_t sz, int gfp) {{ (void)gfp; return calloc(1, sz); }}
static inline void kfree(void *p) {{ free(p); }}

{defines}
{structs}

struct nv_rs_kms_mode_timings {{
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
}};
{hdmi_abi()}
#define is_power_of_2(n) ((n) && !((n) & ((n) - 1U)))
static bool ca_rgb8, ca_multi;
struct nv_rs_kms_device {{
    u32 h_client;
    bool rm_disp_ready, has_physical_connectors, dp_manual_enabled, dp_uhbr_capable;
    u32 dp_link_down_mask;
    int dp_unplug_seq[32];
    struct {{ u32 core_channel_class, max_sors; bool is_gsp_rm; }} caps;
    struct nv_rs_hdmi_link hdmi_link[32], hdmi_edid_link[32];
    u32 ca_boot_dpy;
    struct nv_rs_kms_dp_sink dp_sink[32];
    struct nv_rs_kms_dp_caps_log dp_caps_log[32];
    u32 dp_sink_gen[32];
    struct mutex conn_probe_lock, dp_aux_lock[32];
}};

static bool kms_dp_edid_identity_matches_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
                                                const struct nv_rs_kms_dp_sink *prev,
                                                struct nv_rs_kms_dp_sink *slot) {{
    (void)dev; (void)dpy_id; (void)prev; (void)slot;
    return true;
}}

static u32 mock_cap_rate = 4U; /* HBR3 */
static u32 mock_sor_cap_rate[4] = {{ 0U, 0U, 0U, 0U }}; /* non-zero overrides mock_cap_rate per SOR */
static bool mock_sor_caps_fail[4] = {{ false, false, false, false }};
static u32 mock_sor_caps_calls[4] = {{ 0U, 0U, 0U, 0U }};
static bool mock_sor0_fail_after_first = false;
static u32 mock_dp_vers = 0U;
static u32 mock_uhbr_mask = 0U;
static u8  mock_dpcd_0e = 0x00U;
static u8  mock_dpcd_01[2] = {{ 0x1eU, 0x84U }};
static u8  mock_dpcd_2201[2] = {{ 0x1eU, 0x84U }};
static u8  mock_dpcd_90 = 0x01U;
static u8  mock_dpcd_2206 = 0x01U;
static u8  mock_dpcd_0006 = 0x01U;
static u8  mock_dpcd_2215 = 0x00U;
static bool mock_uhbr_rates_aux_fail = false;
static bool mock_uhbr_ext_coding_aux_fail = false;
static bool mock_uhbr_base_coding_aux_fail = false;
static bool mock_dsc_plan_ok = true;
static u32 mock_caps_calls = 0U;
static u32 mock_aux_calls = 0U;

static bool nvdisp_fourcc_is_10bpc(u32 f) {{ return f == 10U; }}
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u32 frl_rate) {{
    (void)d; (void)dpy; (void)ct; (void)frl_rate; return NVDISP_SOR_PROTO_DP_A;
}}
static int nv_rs_modeset_calc_dp_sst_watermark(const u8 *caps, u32 caps_len,
                                               u32 link_bw, u32 lane_count, u64 pclk_hz,
                                               u32 hactive, u32 htotal, u32 bpc,
                                               u32 *tu, u32 *wm, u32 *hb, u32 *vb) {{
    (void)caps; (void)caps_len; (void)lane_count; (void)pclk_hz; (void)bpc;
    if (hactive <= 60U || htotal <= hactive)
        return -EINVAL;
    /* Mirror tight-HBlank RBR failure / HBR pass from dp_dsc.rs for 1920/1928 @ 148.5 MHz. */
    if (link_bw == 0x06U && (htotal - hactive) < 12U)
        return -ERANGE;
    if (tu) *tu = 64U;
    if (wm) *wm = 20U;
    if (hb) *hb = 10U;
    if (vb) *vb = 10U;
    return 0;
}}
static int nv_rs_modeset_plan_dp_dsc(const u8 *c, u32 cl, const u8 *d, u32 dl,
                                     const struct nv_rs_dp_dsc_mode *m,
                                     struct nv_rs_dp_dsc_plan *out) {{
    (void)c; (void)cl; (void)d; (void)dl;
    memset(out, 0, sizeof(*out));
    if (!mock_dsc_plan_ok || (m->sink_fec_cap & 0x1U) == 0U)
        return -EINVAL;
    out->dsc_enabled = 1U;
    out->link_bw = 0x1eU;
    out->lane_count = 4U;
    return 0;
}}
static u32 kms_rm_control(u32 hc, u32 ho, u32 cmd, void *params, u32 size) {{
    u8 *p = (u8 *)params;
    (void)hc;
    if (cmd == NV0073_CMD_DP_GET_CAPS) {{
        u32 sor_in = 0U, rate;
        /* Minor C5Pjv: independently verify production targets DispCommon (0x00080003). */
        assert(ho == 0x00080003U);
        memcpy(&sor_in, p + 0x04, 4);
        if (sor_in < 4U) {{
            mock_sor_caps_calls[sor_in]++;
            if (mock_sor_caps_fail[sor_in])
                return 0x1fU;
            if (sor_in == 0U && mock_sor0_fail_after_first && mock_sor_caps_calls[0] > 1U)
                return 0x1fU;
        }}
        rate = (sor_in < 4U && mock_sor_cap_rate[sor_in] != 0U)
            ? mock_sor_cap_rate[sor_in] : mock_cap_rate;
        mock_caps_calls++;
        memset(p, 0, size);
        memcpy(p + 0x08, &rate, 4);
        memcpy(p + 0x0c, &mock_dp_vers, 4);
        memcpy(p + 0x10, &mock_uhbr_mask, 4);
        return 0U;
    }}
    if (cmd == NV0073_CMD_DP_AUXCH_CTRL) {{
        u32 addr = 0U, sz_m1 = 0U;
        assert(ho == 0x00080003U);
        mock_aux_calls++;
        memcpy(&addr, p + 0x10, 4);
        memcpy(&sz_m1, p + 0x24, 4);
        if (mock_uhbr_ext_coding_aux_fail && addr == NV_DPCD20_MAIN_LINK_CODING_CAP)
            return 0x1fU;
        if (mock_uhbr_base_coding_aux_fail && addr == NV_DPCD_MAIN_LINK_CODING_CAP)
            return 0x1fU;
        if (mock_uhbr_rates_aux_fail && addr == NV_DPCD20_128B_132B_LINK_RATES)
            return 0x1fU;
        u32 len = sz_m1 + 1U;
        u32 reply = 0U;
        memset(p + 0x14, 0, 16);
        if (addr == NV_DPCD14_TRAINING_AUX_RD_INTERVAL) {{
            p[0x14] = mock_dpcd_0e;
        }} else if (addr == NV_DPCD_REV) {{
            p[0x15] = mock_dpcd_01[0];
            p[0x16] = mock_dpcd_01[1];
        }} else if (addr == NV_DPCD14_EXTENDED_REV) {{
            p[0x15] = mock_dpcd_2201[0];
            p[0x16] = mock_dpcd_2201[1];
        }} else if (addr == NV_DPCD_MAX_LINK_RATE || addr == NV_DPCD14_EXTENDED_MAX_LINK_RATE) {{
            p[0x14] = (addr == NV_DPCD_MAX_LINK_RATE) ? mock_dpcd_01[0] : mock_dpcd_2201[0];
            if (len > 1U)
                p[0x15] = (addr == NV_DPCD_MAX_LINK_RATE) ? mock_dpcd_01[1] : mock_dpcd_2201[1];
        }} else if (addr == NV_DPCD14_FEC_CAPABILITY) {{
            p[0x14] = mock_dpcd_90;
        }} else if (addr == NV_DPCD20_MAIN_LINK_CODING_CAP) {{
            p[0x14] = mock_dpcd_2206;
        }} else if (addr == NV_DPCD_MAIN_LINK_CODING_CAP) {{
            p[0x14] = mock_dpcd_0006;
        }} else if (addr == NV_DPCD20_128B_132B_LINK_RATES) {{
            p[0x14] = mock_dpcd_2215;
        }} else if (addr == NV_DPCD14_DSC_CAPS_BASE) {{
            p[0x14] = 0x01U;
        }}
        memcpy(p + 0x24, &len, 4);
        memcpy(p + 0x28, &reply, 4);
        return 0U;
    }}
    return 0U;
}}

{funcs_code}

static void seed_sink(struct nv_rs_kms_device *dev) {{
    u32 gen = kms_dp_sink_begin_obs(dev, 0x2000U);

    kms_dp_refresh_sink_caps_gsp(dev, 0x2000U, true, gen);
}}
static int validate_cached(struct nv_rs_kms_device *dev, u32 dpy, u32 ct, u32 sor,
                           const struct nv_rs_kms_mode_timings *mode, bool bpc) {{
    struct nv_rs_kms_dp_sink sink;
    u32 before = mock_aux_calls;
    int rc;

    kms_dp_sink_load(dev, dpy, &sink);
    rc = kms_validate_mode_locked(dev, dpy, ct, sor, mode, &sink, bpc);
    assert(mock_aux_calls == before);
    return rc;
}}

int main(void) {{
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_mode_timings m_4k120 = {{
        .pixel_clock_khz = 1188000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
    }};
    struct nv_rs_kms_mode_timings m_margin = {{
        .pixel_clock_khz = 1075000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
    }};
    struct nv_rs_kms_mode_timings m_4k144 = {{
        .pixel_clock_khz = 1269000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
    }};
    struct nv_rs_kms_mode_timings m_2l_uhbr10 = {{
        .pixel_clock_khz = 800000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
    }};
    struct nv_rs_kms_mode_timings m_uhbr135 = {{
        .pixel_clock_khz = 1650000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
    }};
    struct nv_rs_kms_mode_timings m_narrow = {{
        .pixel_clock_khz = 148500U, .hdisplay = 32U, .htotal = 100U, .vdisplay = 480U, .vtotal = 525U
    }};
    struct nv_rs_kms_mode_timings m_tight_hb = {{
        .pixel_clock_khz = 148500U, .hdisplay = 1920U, .htotal = 1928U, .vdisplay = 1080U, .vtotal = 1125U
    }};

    /* 1. C97D UHBR GPU + HBR3-only DSC monitor at 4K@120Hz (28.512 Gbps > 25.92 Gbps):
     * MUST be rejected (-EINVAL) because manual DP DSC is refused on UHBR-capable GPUs! */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0xc1d00001U;
    dev.rm_disp_ready = true;
    dev.has_physical_connectors = true;
    dev.caps.core_channel_class = 0xc97dU;
    dev.caps.max_sors = 4U;
    /* Validate effective HDMI character rate without changing DP policy. */
    dev.caps.is_gsp_rm = true;
    struct nv_rs_kms_mode_timings tmds = m_4k120;
    struct nv_rs_hdmi_output out;
    /* A direct timing request does not populate the GSP sink record. */
    tmds.pixel_clock_khz = 340000U;
    assert(!kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 10, NULL, false, &out));
    assert(out.bpc == 8 && !out.frl_rate && out.source_10bpc);
    tmds.pixel_clock_khz = 340001U;
    assert(kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, false, &out) == -EBUSY);
    tmds.pixel_clock_khz = 594000U;
    assert(kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, false, &out) == -EBUSY);
    assert(kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, true, &out) == -EBUSY);
    /* The selected EDID remains authoritative for discovery and
     * TEST_ONLY. A failed SET must not authorize 594 MHz programming. */
    dev.hdmi_edid_link[0].max_tmds_mhz = 600;
    assert(!kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, false, NULL));
    assert(!kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, false, &out));
    assert(out.bpc == 8 && !out.frl_rate);
    assert(kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, true, &out) == -EBUSY);
    /* An HDMI LLC block can end after the physical address. Its
     * implicit 340 MHz budget is final too, even after a hotplug clear. */
    struct nv_rs_hdmi_sinks sinks = {{0}};
    u8 llc[256] = {{
        0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0,
        [18] = 1, 4, [126] = 1,
        [128] = 2, 3, 10, 0, 0x65, 3, 0x0c, 0, 0x10, 0, [255] = 0x6d
    }};
    nv_rs_nvkms_hdmi_probe(&sinks, 1, 1, 1);
    assert(nv_rs_nvkms_hdmi_sink(&sinks, 1, llc, sizeof(llc), 0xc97d, sinks.generation[0]));
    dev.hdmi_edid_link[0] = sinks.sinks[0].link;
    dev.hdmi_link[0] = nv_rs_nvkms_hdmi_finish(&sinks, 1, true);
    assert(kms_validate_hdmi_output_locked(&dev, 1, &tmds, false, true, &out) == -EINVAL);
    assert(kms_validate_hdmi_output_locked(&dev, 1, &tmds, false, false, &out) == -EINVAL);
    tmds.pixel_clock_khz = 340000U;
    assert(!kms_validate_hdmi_output_locked(&dev, 1, &tmds, false, true, &out) && out.bpc == 8);
    tmds.pixel_clock_khz = 594000U;
    nv_rs_nvkms_hdmi_hotplug(&sinks, 1);
    dev.hdmi_link[0] = nv_rs_nvkms_hdmi_finish(&sinks, 1, true);
    assert(kms_validate_hdmi_output_locked(&dev, 1, &tmds, false, true, &out) == -EBUSY);
    assert(nv_rs_nvkms_hdmi_sink(&sinks, 1, llc, sizeof(llc), 0xc97d, sinks.generation[0]));
    assert(sinks.ready == 1);
    dev.hdmi_link[0] = nv_rs_nvkms_hdmi_finish(&sinks, 1, false);
    assert(kms_validate_hdmi_output_locked(&dev, 1, &tmds, false, true, &out) == -EBUSY);
    /* A same-route reprobe lowers the ceiling before the hold. A
     * rejected SET and retry cannot authorize the old 297 MHz mode. */
    struct nv_rs_kms_mode_timings uhd = tmds;
    uhd.htotal = 4400;
    uhd.pixel_clock_khz = 297000;
    assert(!kms_validate_hdmi_output_locked(&dev, 1, &uhd, false, false, &out));
    llc[130] = 12;
    llc[132] = 0x67;
    llc[138] = 0x10; /* DC_30bit */
    llc[139] = 33;   /* 165 MHz */
    llc[255] = 0;
    for (u32 i = 128; i < 255; ++i)
        llc[255] -= llc[i];
    assert(nv_rs_nvkms_hdmi_sink(&sinks, 1, llc, sizeof(llc), 0xc97d, sinks.generation[0]));
    dev.hdmi_edid_link[0] = sinks.sinks[0].link;
    assert(kms_validate_hdmi_output_locked(&dev, 1, &uhd, false, false, &out) == -EINVAL);
    for (u32 i = 0; i < 2; ++i) {{
        nv_rs_nvkms_hdmi_retry(&sinks, 1);
        assert(sinks.ready == 1);
        dev.hdmi_link[0] = nv_rs_nvkms_hdmi_finish(&sinks, 1, false);
        assert(kms_validate_hdmi_output_locked(&dev, 1, &uhd, false, true, &out) == -EBUSY);
    }}
    uhd.pixel_clock_khz = 125000;
    assert(!kms_validate_hdmi_output_locked(&dev, 1, &uhd, true, false, &out) && out.bpc == 10);
    assert(!kms_validate_hdmi_output_locked(&dev, 1, &uhd, true, true, &out) && out.bpc == 8);
    uhd.pixel_clock_khz = 165000;
    assert(!kms_validate_hdmi_output_locked(&dev, 1, &uhd, true, true, &out));
    assert(out.bpc == 8 && !out.frl_rate && out.source_10bpc);
    uhd.pixel_clock_khz++;
    assert(kms_validate_hdmi_output_locked(&dev, 1, &uhd, true, true, &out) == -EBUSY);
    nv_rs_nvkms_hdmi_retry(&sinks, 1);
    dev.hdmi_link[0] = nv_rs_nvkms_hdmi_finish(&sinks, 1, true);
    assert(kms_validate_hdmi_output_locked(&dev, 1, &uhd, true, true, &out) == -EINVAL);
    dev.hdmi_link[0].max_tmds_mhz = 340;
    assert(kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, true, &out) == -EINVAL);
    dev.hdmi_link[0].max_tmds_mhz = 600;
    dev.hdmi_link[0].flags = NV_RS_HDMI_DC30;
    assert(kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, true, &out) == 0);
    assert(kms_validate_output_bpc_locked(&dev, 2U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, true, &out) == -EBUSY);
    /* Both the selected and confirmed links use the C9 core's RGB10 TMDS limit. */
    dev.hdmi_edid_link[0] = dev.hdmi_link[0];
    for (u32 confirmed = 0; confirmed <= 1; ++confirmed) {{
        tmds.pixel_clock_khz = 324000U;
        assert(!kms_validate_hdmi_output_locked(&dev, 1, &tmds, true, confirmed, &out));
        assert(out.bpc == 10 && !out.frl_rate);
        tmds.pixel_clock_khz++;
        assert(!kms_validate_hdmi_output_locked(&dev, 1, &tmds, true, confirmed, &out));
        assert(out.bpc == 8 && !out.frl_rate && out.source_10bpc);
    }}
    tmds.pixel_clock_khz = 497750U; /* GA104 XB30 surface, HDMI 2.0, #737 */
    assert(kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 10, NULL, true, &out) == 0);
    assert(out.bpc == 8 && !out.frl_rate);
    dev.hdmi_link[0].max_frl_rate = 3;
    assert(kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 10, NULL, true, &out) == 0);
    assert(out.bpc == 10 && out.frl_rate == 2);

    /* Mode enumeration has no framebuffer yet. A sink can accept FRL
     * even if its TMDS ceiling is below 600 MHz. */
    dev.hdmi_link[0].max_tmds_mhz = 340;
    tmds.pixel_clock_khz = 500000U;
    assert(!kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 10, NULL, true, &out));
    assert(out.bpc == 10 && out.frl_rate == 2);
    assert(!kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, true, &out));
    assert(out.bpc == 8 && out.frl_rate == 2);

    /* Non-GSP does not publish GSP sink limits. Preserve its trainer bands. */
    dev.caps.is_gsp_rm = false;
    tmds.pixel_clock_khz = 324000U;
    assert(!kms_validate_hdmi_output_locked(&dev, 1, &tmds, true, true, &out));
    assert(out.bpc == 10 && !out.frl_rate);
    tmds.pixel_clock_khz++;
    assert(!kms_validate_hdmi_output_locked(&dev, 1, &tmds, true, true, &out));
    assert(out.bpc == 10 && out.frl_rate == 3);
    tmds.pixel_clock_khz = 1188000U;
    out = (struct nv_rs_hdmi_output){{0}};
    assert(!kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 0, NULL, true, &out));
    assert(out.bpc == 8 && out.frl_rate == 5);
    tmds.pixel_clock_khz = 594000U;
    assert(!kms_validate_output_bpc_locked(&dev, 1U, NV_RS_KMS_CONN_HDMI, 0, &tmds, 10, NULL, true, &out));
    assert(out.bpc == 10 && out.frl_rate == 3);
    dev.caps.is_gsp_rm = true;
    assert(mock_caps_calls == 0U && mock_aux_calls == 0U);

    mock_dp_vers = 0x7U;
    mock_uhbr_mask = 0x1U;
    mock_dpcd_01[0] = 0x1eU;
    mock_dpcd_01[1] = 0x84U; /* 4 lanes */
    mock_dpcd_2206 = 0x01U; /* 8b/10b only */
    mock_dpcd_2215 = 0x00U;
    /* Empty cache is the fake ceiling and issues no AUX. */
    assert(mock_aux_calls == 0U);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k120, 0U) == -EINVAL);
    seed_sink(&dev);
    assert(mock_aux_calls > 0U);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k120, 0U) == -EINVAL);
    assert(mock_caps_calls > 0U);

    /* 2. Same C97D UHBR GPU + HBR3-only monitor in the 0.6% margin band (25.8 Gbps <= 25.92 Gbps):
     * allowed to fall through to RM-managed uncompressed HBR3 x4! */
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_margin, 0U) == 0);

    /* 3. Same C97D GPU + 4-lane UHBR10 monitor (DPCD 0x2206 bit1 + 0x2215 bit0):
     * 4K@144Hz (30.456 Gbps <= 38.68 Gbps) passes, while 39.6 Gbps (> 38.68 Gbps) fails! */
    mock_dpcd_2206 = 0x03U;
    mock_dpcd_2215 = 0x01U; /* UHBR10 */
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k144, 0U) == 0);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_uhbr135, 0U) == -EINVAL);

    /* 3b. Major C5Pjk: 2-lane UHBR10 monitor carries 19.34 Gbps -> 30.456 Gbps MUST reject,
     * 19.2 Gbps passes on 2L UHBR10, and 30.456 Gbps passes on 2L UHBR20 (38.685 Gbps)! */
    mock_dpcd_01[1] = 0x82U; /* 2 lanes */
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k144, 0U) == -EINVAL);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_2l_uhbr10, 0U) == 0);
    mock_uhbr_mask = 0x7U;
    mock_dpcd_2215 = 0x02U; /* UHBR20 */
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k144, 0U) == 0);
    mock_dpcd_01[1] = 0x84U; /* restore 4 lanes */

    /* 3c. An unreadable or zero sink UHBR mask is not the GPU mask. 4K144 does not
     * fit HBR3, so every unknown-UHBR case rejects. */
    mock_uhbr_mask = 0x1U;
    mock_dpcd_2206 = 0x03U;
    mock_dpcd_0006 = 0x01U;
    mock_dpcd_2215 = 0x00U;
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k144, 0U) == -EINVAL);
    mock_uhbr_rates_aux_fail = true;
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k144, 0U) == -EINVAL);
    mock_dpcd_01[1] = 0x82U; /* 2 lanes: UHBR10 x2 cannot carry 30.456 Gbps either */
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k144, 0U) == -EINVAL);
    mock_uhbr_rates_aux_fail = false;
    mock_dpcd_01[1] = 0x84U;

    /* Only extended 0x02206 fails, base 0x00006 reads 0x01 (8b/10b only) -> rejected! */
    mock_uhbr_ext_coding_aux_fail = true;
    mock_uhbr_base_coding_aux_fail = false;
    mock_dpcd_0006 = 0x01U;
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k144, 0U) == -EINVAL);

    /* Extended 0x02206 reads 0x00 and base 0x00006 fails: UHBR stays unknown, rejected. */
    mock_uhbr_ext_coding_aux_fail = false;
    mock_dpcd_2206 = 0x00U;
    mock_uhbr_base_coding_aux_fail = true;
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k144, 0U) == -EINVAL);

    /* Both 0x02206 and 0x00006 fail: UHBR stays unknown, rejected. */
    mock_uhbr_ext_coding_aux_fail = true;
    mock_uhbr_base_coding_aux_fail = true;
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k144, 0U) == -EINVAL);
    mock_uhbr_ext_coding_aux_fail = false;
    mock_uhbr_base_coding_aux_fail = false;
    mock_dpcd_2206 = 0x03U;

    /* 4. DPCD 0x2215 bit 2 (0x04 = UHBR13.5) maps to NVIDIA uhbr_mask bit 1 (0x2): passes 39.6 Gbps! */
    mock_uhbr_mask = 0x3U; /* UHBR10 | UHBR13.5 */
    mock_dpcd_2215 = 0x04U; /* UHBR13.5 */
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_uhbr135, 0U) == 0);

    /* 5. Ada C77D (non-UHBR) + DSC monitor: 4K@120Hz passes with FEC on both DP & eDP,
     * and MUST reject without FEC on BOTH DP & eDP (Minor C5tMs)! */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0xc1d00001U;
    dev.rm_disp_ready = true;
    dev.has_physical_connectors = true;
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.max_sors = 4U;
    mock_dp_vers = 0U;
    mock_uhbr_mask = 0U;
    mock_dpcd_01[0] = 0x1eU;
    mock_dpcd_01[1] = 0x84U;
    mock_dpcd_90 = 0x01U;
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k120, 0U) == 0);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_EDP, 0U, &m_4k120, 0U) == 0);
    mock_dpcd_90 = 0x00U;
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k120, 0U) == -EINVAL);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_EDP, 0U, &m_4k120, 0U) == -EINVAL);

    /* 5b. Arch Minor: Fallback sor_index=0 reporting HBR2 (rate=3) MUST NOT reject a 24 Gbps
     * uncompressed HBR3 mode when eligible SOR 1 supports HBR3 (rate=4); rejects only if ALL SORs are HBR2! */
    {{
        struct nv_rs_kms_mode_timings m_24g = {{
            .pixel_clock_khz = 1000000U, .hdisplay = 3840U, .htotal = 4000U, .vdisplay = 2160U, .vtotal = 2222U
        }};
        mock_dpcd_01[0] = 0x1eU;
        mock_dpcd_01[1] = 0x84U;
        mock_dpcd_90 = 0x00U; /* no DSC */
        mock_sor_cap_rate[0] = 3U; /* HBR2 */
        mock_sor_cap_rate[1] = 4U; /* HBR3 */
        mock_sor_cap_rate[2] = 3U;
        mock_sor_cap_rate[3] = 3U;
        assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_24g, 0U) == 0);
        mock_sor_cap_rate[1] = 3U; /* All SORs HBR2 -> 24 Gbps cannot fit any eligible SOR! */
        assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_24g, 0U) == -EINVAL);

        /* Minor C6Kkr: Failed DP_GET_CAPS on alternate SORs MUST NOT override verified HBR2 pref_sor! */
        mock_sor_cap_rate[0] = 3U; /* HBR2 verified */
        mock_sor_caps_fail[1] = true;
        mock_sor_caps_fail[2] = true;
        mock_sor_caps_fail[3] = true;
        assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_24g, 0U) == -EINVAL);
        memset(mock_sor_cap_rate, 0, sizeof(mock_sor_cap_rate));

        /* Minor C6Kkz: DSC planning reuses SOR 0's first successful DP_GET_CAPS reply without
         * re-querying (even if a second query on SOR 0 would fail and alternates fail)! */
        mock_dpcd_90 = 0x01U;
        seed_sink(&dev);
        memset(mock_sor_caps_calls, 0, sizeof(mock_sor_caps_calls));
        mock_sor0_fail_after_first = true;
        assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_4k120, 0U) == 0);
        assert(mock_sor_caps_calls[0] == 1U);
        mock_sor0_fail_after_first = false;
        memset(mock_sor_caps_fail, 0, sizeof(mock_sor_caps_fail));
    }}

    /* 6. Manual SST watermark check (Additional Minor): narrow hdisplay=32 passes RM-managed SST
     * (!dp_manual_enabled) unchanged, rejects when dp_manual_enabled=true; tight HBlank steps up
     * to HBR when available and rejects on RBR-only links! */
    dev.dp_manual_enabled = false;
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_narrow, 0U) == 0);
    dev.dp_manual_enabled = true;
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_narrow, 0U) == -EINVAL);
    mock_dpcd_01[0] = 0x0aU; /* HBR -> RBR fails tight HBlank, HBR passes */
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_tight_hb, 0U) == 0);
    mock_dpcd_01[0] = 0x06U; /* RBR-only -> no candidate passes */
    seed_sink(&dev);
    assert(validate_cached(&dev, 0x2000U, NV_RS_KMS_CONN_DP, 0U, &m_tight_hb, 0U) == -EINVAL);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "validate_mode_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c",
                 f"-I{ROOT / 'kernel-open/nvidia-modeset'}", "-", "-x", "none",
                 hdmi_lib(tmp), "-ldl", "-lm", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "validate_mode_rejects_unavailable_dsc", cwd=tmp)

    def test_alloc_device_propagates_open_error_and_retiring_predicate_lockfree(self):
        """CodeRabbit PRRT_kwDOV-kH5s7DBS6I + PRRT_kwDOV-kH5s7DBS6L:
        1) kms_has_retiring_session() must use nv_rs_kms_closing_lock spinlock,
           never mutex_lock(&nv_rs_kms_lock) inside wait_event().
        2) nv_rs_modeset_alloc_device() must propagate kms_open_device() errors
           (e.g. -EBUSY from an unretired retained session) for enumerated GPUs
           instead of publishing STATUS_SUCCESS with num_disps=0, while keeping
           virtual fallback only for rm_device_id >= count."""
        src = MODESET_SOURCE.read_text(encoding="utf-8")
        has_retiring = extract_function(src, "static bool kms_has_retiring_session(u32 gpu_id)")
        self.assertNotIn("mutex_lock", has_retiring)
        self.assertIn("nv_rs_kms_closing_lock", has_retiring)

        open_for_rm = (
            extract_function(src, "static int kms_rm_query_device_instance(")
            + "\n"
            + extract_function(src, "static int kms_resolve_rm_device_instance(")
            + "\n"
            + extract_function(src, "static int kms_device_perm_rm_inst(")
            + "\n"
            + extract_function(src, "static bool kms_live_gpu_id_for_rm_instance(")
            + "\n"
            + extract_function(src, "static int kms_open_verified_rm_device(")
            + "\n"
            + extract_function(src, "static void kms_free_or_retain_temp_root(")
            + "\n"
            + extract_function(src, "static int kms_gpu_id_for_rm_instance(")
            + "\n"
            + extract_function(src, "static int kms_open_for_rm_device(")
        )
        init_disp_fn = extract_block(
            src, "static void kms_init_rm_display_session(", "#undef KMS_MARK\n}"
        )
        init_disp_macros = "\n".join(
            line for line in src.splitlines()
            if line.startswith((
                "#define NV_KMS_H_",
                "#define NV0073_CMD_SYSTEM_GET_NUM_HEADS ",
                "#define NV_UDISP_CHANNEL_STRIDE ",
                "#define NVDISP_PB_RING_BYTES ",
                "#define NVDISP_PB_PUT_LIMIT ",
                "#define NVDISP_NOTIFIER_SIZE ",
                "#define NVDISP_CORE_WIN_SET_CTRL_BASE ",
                "#define NVDISP_CORE_WIN_FMT_BOUNDS_OFF ",
                "#define NVDISP_CORE_WIN_ROTATED_FMT_BOUNDS_OFF ",
                "#define NVDISP_CORE_WIN_USAGE_BOUNDS_OFF ",
                "#define NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER ",
                "#define NVDISP_CORE_SET_NOTIFIER_ADDR_HI ",
                "#define NVDISP_CORE_SET_NOTIFIER_ADDR_LO ",
                "#define NVDISP_C9_ADDR_APERTURE_SYSMEM_COH ",
                "#define NVDISP_C9_ADDR_VALID ",
            ))
        )
        init_disp_query = (
            extract_function(src, "static int kms_rm_query_device_instance(")
            + "\n"
            + extract_function(src, "static int kms_resolve_rm_device_instance(")
        )
        reply_failed = extract_function(src, "static void kms_alloc_reply_failed_locked(")
        queue_event = extract_function(src, "static void nv_rs_modeset_queue_dpy_changed(")
        broadcast = extract_function(src, "static void nv_rs_modeset_broadcast_hotplug_event(")
        alloc_dev = extract_function(src, "static long nv_rs_modeset_alloc_device(")
        client_abi = extract_function(src, "static u32 nv_rs_kms_client_abi(")
        next_event = extract_function(src, "static long nv_rs_modeset_get_next_event(")
        poll = extract_function(src, "static __poll_t nv_rs_modeset_poll(")
        declare_interest = extract_function(src, "static long nv_rs_modeset_declare_event_interest(")
        since_615 = extract_function(src, "static bool nv_rs_kms_client_since_615(")
        cmd_since_615 = extract_function(src, "static bool nv_rs_kms_cmd_since_615(")
        ioctl = extract_function(src, "static long nv_rs_modeset_ioctl(")
        # The dispatch reaches these three; every other command is out of scope here.
        others = sorted(set(re.findall(r"return (nv_rs_modeset_\w+)\(", ioctl)) - {
            "nv_rs_modeset_alloc_device",
            "nv_rs_modeset_get_next_event",
            "nv_rs_modeset_declare_event_interest",
        })
        other_cmds = "\n".join(f"#define {name}(...) (-EOPNOTSUPP)" for name in others)
        dpy_change = extract_block(src, "struct nv_rs_kms_dpy_change {", "\n};")
        event_item = extract_block(src, "struct nv_rs_kms_event_item {", "\n};")
        alloc_abi = "\n".join(
            line for line in src.splitlines()
            if line.startswith((
                "#define NV_RS_KMS_VERSION_LEN ",
                "#define NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET ",
                "#define NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS ",
                "#define NV_RS_KMS_CLIENT_",
                "#define NV_RS_KMS_GET_NEXT_EVENT_",
                "#define NV_RS_KMS_EVENT_QUEUE_CAP ",
                "#define NV_RS_KMS_CMD_",
                "#define NV_RS_KMS_SIMPLE_8B_SIZE ",
                "#define NV_RS_FD_ROLE_",
            ))
        ) + "\n" + extract_block(
            src, "struct nv_rs_kms_alloc_device_req_head {", "\tu32 disp_handles[8];\n};"
        )

        harness = f"""
#define _POSIX_C_SOURCE 200809L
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
#define __user
#define GFP_KERNEL 0
#define U64_MAX (~0ULL)
#define NV_RS_KMS_MAX_GPUS 32U
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_MAX_CONNECTORS 16U
#define NV_RS_KMS_MAX_DEVICES_PER_FILE 8U
{alloc_abi}
#define WRITE_ONCE(x, v) ((x) = (v))
#define ARRAY_SIZE(x) (sizeof(x) / sizeof((x)[0]))

static void *kcalloc(size_t n, size_t sz, int gfp) {{ (void)gfp; return calloc(n, sz); }}
static void *kzalloc(size_t sz, int gfp) {{ (void)gfp; return calloc(1, sz); }}
static void kfree(void *p) {{ free(p); }}
static int copy_from_user(void *dst, const void *src, size_t n) {{ memcpy(dst, src, n); return 0; }}
static int fail_copy_to_user;
static void (*during_copy_to_user)(void);
static int copy_to_user(void *dst, const void *src, size_t n) {{
    void (*hook)(void) = during_copy_to_user;
    during_copy_to_user = NULL;
    if (hook) hook();
    if (fail_copy_to_user) return 1;
    memcpy(dst, src, n); return 0;
}}
static int nv_rs_modeset_owner_lock, nv_rs_modeset_files_lock, nv_rs_kms_lock;
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define spin_lock_irqsave(l, f) do {{ (void)(l); (f) = 0; }} while (0)
#define spin_unlock_irqrestore(l, f) do {{ (void)(l); (void)(f); }} while (0)

struct nv_rs_kms_ioctl_params {{ u64 address; u32 size; u32 cmd; }};
struct nv_rs_kms_connector_info {{ u32 dpy_id; }};
struct nv_rs_kms_gpu_caps {{ u8 display_present; }};
struct nv_rs_kms_device {{
    struct nv_rs_kms_device *link;
    u32 refcount; u32 gpu_id; u32 h_client; u32 num_heads;
    bool removing; bool is_placeholder; bool rm_open;
    bool perm_rm_inst_latched; u32 perm_rm_inst;
    struct nv_rs_kms_gpu_caps caps;
}};
struct nv_rs_kms_device_slot {{
    bool in_use; bool has_ownership; bool conns_valid;
    u32 handle; u32 rm_device_id; u32 gpu_id; u32 mig_device;
    u32 num_disps; u32 num_heads; u32 num_conns;
    bool handle_returned; u32 num_early; u32 early_dpy_mask[NV_RS_KMS_EVENT_QUEUE_CAP - 1U];
    struct nv_rs_kms_device *kms_dev;
    struct nv_rs_kms_connector_info conns[NV_RS_KMS_MAX_CONNECTORS];
}};
{dpy_change}
{event_item}
typedef struct {{ int v; }} atomic_t;
#define ATOMIC_INIT(n) {{ (n) }}
static int atomic_cmpxchg(atomic_t *a, int old, int new) {{
    int was = a->v;
    if (was == old) a->v = new;
    return was;
}}
struct file {{ void *private_data; }};
struct nv_rs_modeset_file {{
    int lock;
    atomic_t fd_role;
    u32 next_handle;
    u32 abi;
    bool abi_committed;
    u32 abi_replies;
    struct nv_rs_modeset_file *open_link;
    int event_wq;
    u32 event_interest_mask, ev_head, ev_tail;
    bool unicast_event_pending;
    struct nv_rs_kms_dpy_change events[NV_RS_KMS_EVENT_QUEUE_CAP];
    struct nv_rs_kms_device_slot devices[NV_RS_KMS_MAX_DEVICES_PER_FILE];
}};
static struct nv_rs_modeset_file *nv_rs_modeset_open_files;
static struct nv_rs_kms_device *nv_rs_kms_devices;
struct nv_rs_kms_retained_session {{
    struct nv_rs_kms_retained_session *link, *retiring_link, *retained_mem_list;
    u64 seq; u32 gpu_id, h_client;
}};
static struct nv_rs_kms_retained_session *nv_rs_retained_session_list;
static u64 nv_rs_retire_seq_gen;
#define INIT_LIST_HEAD(h) do {{ *(h) = NULL; }} while (0)
#define list_add_tail(n, h) do {{ *(n) = *(h); *(h) = (struct nv_rs_kms_retained_session *)(n); }} while (0)
#define atomic64_inc_return(p) (++(*(p)))
#define usleep_range(a, b) do {{ (void)(a); (void)(b); }} while (0)
#define pr_warn(...) ((void)0)
#define READ_ONCE(x) (x)
#define smp_load_acquire(p) (*(p))
#define smp_store_release(p, v) (*(p) = (v))
#define wake_up_interruptible(q) ((void)(q))
#define list_for_each_entry(f, head, m) for (f = *(head); f; f = f->m)

static bool virtual_display = true;
static u32 mock_gpu_count = 1U;
static u32 mock_gpu_ids[4] = {{ 0x10U, 0, 0, 0 }};
static int mock_open_rc = 0;
static struct nv_rs_kms_device mock_dev_phys = {{ .gpu_id = 0x10U, .num_heads = 2U, .caps = {{ .display_present = 1 }} }};
static struct nv_rs_kms_device mock_dev_phys2 = {{ .gpu_id = 0x20U, .num_heads = 2U, .caps = {{ .display_present = 1 }} }};
static struct nv_rs_kms_device mock_dev_virt = {{ .gpu_id = 0x0U, .num_heads = 1U, .caps = {{ .display_present = 1 }} }};

static u32 kms_enumerate_gpus(u32 *out, u32 max) {{
    u32 n = mock_gpu_count < max ? mock_gpu_count : max;
    memcpy(out, mock_gpu_ids, n * sizeof(u32));
    return n;
}}
static void (*on_kms_open_device)(void);
static int mock_closed_count;
static int kms_open_device(u32 gpu_id, struct nv_rs_kms_device **out_dev) {{
    if (on_kms_open_device)
        on_kms_open_device();
    if (gpu_id == 0x10U) {{
        if (mock_open_rc != 0) return mock_open_rc;
        if (mock_dev_phys.refcount == 0U)
            mock_dev_phys.perm_rm_inst_latched = false;
        *out_dev = &mock_dev_phys;
        return 0;
    }}
    if (gpu_id == 0x20U) {{
        if (mock_open_rc != 0) return mock_open_rc;
        if (mock_dev_phys2.refcount == 0U)
            mock_dev_phys2.perm_rm_inst_latched = false;
        *out_dev = &mock_dev_phys2;
        return 0;
    }}
    *out_dev = &mock_dev_virt;
    return 0;
}}
static void kms_close_device(struct nv_rs_kms_device *d) {{ (void)d; mock_closed_count++; }}
static int kms_find_device_instance_strict(u32 gpu_id, u32 *out_inst) {{
    for (u32 i = 0; i < mock_gpu_count; i++) {{
        if (mock_gpu_ids[i] == gpu_id) {{
            *out_inst = i;
            return 0;
        }}
    }}
    return -ENODEV;
}}
/* RM's deviceInstance/subDeviceInstance per enumerated GPU; bit `i` in
 * mock_rm_answer_mask selects whether GPU `i` answers
 * NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 (0x00000205, 32-byte payload). */
static u32 mock_rm_answer_mask = 0U;
static u32 mock_rm_inst[4] = {{ 0, 0, 0, 0 }};
static u32 mock_rm_sub_inst[4] = {{ 0, 0, 0, 0 }};
static bool mock_rm_query_device_instance_check_client(u32 h_client) {{
    return h_client == 0xc1d00001U || h_client == 0xc1d00099U;
}}
static void churn_rm_inst_during_open(void) {{
    mock_rm_inst[0] = 0U;
    mock_rm_inst[1] = 1U;
}}
static void attach_sole_gpu_as_inst1_during_open(void) {{
    mock_dev_phys.rm_open = true;
    mock_dev_phys.h_client = 0xc1d00099U;
    mock_rm_answer_mask = 0x1U;
    mock_rm_inst[0] = 1U;
}}
static u32 mock_alloc_root_rc = 0U;
static bool mock_alloc_root_zero_handle = false;
static bool mock_fail_root_free = false;
static int mock_root_free_attempts;
static int mock_root_live;
static void kms_retire_retained_sessions(u32 gpu_id, bool filter_gpu) {{
    (void)gpu_id; (void)filter_gpu;
}}
static u32 kms_rm_alloc_root(u32 *out) {{
    if (mock_alloc_root_rc != 0U) {{
        *out = 0U;
        return mock_alloc_root_rc;
    }}
    if (mock_alloc_root_zero_handle) {{
        *out = 0U;
        return 0U;
    }}
    mock_root_live++;
    *out = 0xc1d00001U;
    return 0U;
}}
static bool kms_rm_free_confirmed(u32 r, u32 p, u32 o) {{
    assert(r == 0xc1d00001U && p == 0U && o == r);
    mock_root_free_attempts++;
    if (mock_fail_root_free)
        return false;
    mock_root_live--;
    return true;
}}
static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 params_size) {{
    u32 *words = (u32 *)params;
    assert(mock_rm_query_device_instance_check_client(h_client));
    assert(h_object == h_client && cmd == 0x00000205U && params_size == 32U);
    for (u32 i = 0; i < mock_gpu_count; i++) {{
        if (mock_gpu_ids[i] == words[0]) {{
            if (!(mock_rm_answer_mask & (1U << i)))
                return 0x57U;
            words[1] = 0x1U;
            words[2] = mock_rm_inst[i];
            words[3] = mock_rm_sub_inst[i];
            return 0U;
        }}
    }}
    return 0x57U;
}}
static bool mock_removing = false;
static bool kms_dev_removing_locked(const struct nv_rs_kms_device *d) {{ (void)d; return mock_removing; }}
static int kms_query_connectors(struct nv_rs_kms_device *d, struct nv_rs_kms_connector_info *c, u32 max, u32 *out_n) {{
    (void)d; (void)c; (void)max; *out_n = 1U; return 0;
}}
static int nv_rs_nvkms_validate_alloc_device(u64 a, u32 sz, u32 rm_id, u32 mig) {{
    (void)a; (void)sz; (void)rm_id; (void)mig; return 0;
}}
static void nv_rs_modeset_release_owner_locked(struct nv_rs_modeset_file *f, u32 h, bool b) {{
    (void)f; (void)h; (void)b;
}}
static void kms_cancel_vblank_waiters(struct nv_rs_kms_device *d, struct nv_rs_modeset_file *f, u32 h, bool a) {{
    (void)d; (void)f; (void)h; (void)a;
}}

{open_for_rm}
static int nv_rs_nvkms_validate_get_next_event(u64 a, u32 s) {{ (void)a; return s == NV_RS_KMS_GET_NEXT_EVENT_SIZE ? 0 : -EINVAL; }}
{client_abi}
{reply_failed}
{queue_event}
{alloc_dev}
{broadcast}
{next_event}
/* The numbers of 615 that the event commands have, and the sizes of their params ({{31, 48}} and {{32, 8}}). */
static int nv_rs_nvkms_cmd_from_615(u32 cmd) {{ return cmd == 31U || cmd == 32U ? (int)cmd + 1 : -EINVAL; }}
static bool nv_rs_nvkms_cmd_size_since_615(u32 cmd, u32 size) {{
    return (cmd == 31U && size == 48U) || (cmd == 32U && size == 8U);
}}
static int nv_rs_nvkms_event_interest_ok(u64 a, u32 s, bool since_615, u32 mask) {{
    (void)a;
    return s == 8U && !(mask & ~(since_615 ? 0x7fU : 0x3fU)) ? 0 : -EINVAL;
}}
#define NV_RS_KMS_IOCTL_IOWR 0x6dU
#define pr_debug(...) ((void)0)
#define DECLARE_BITMAP(name, bits) unsigned long name[(bits) / 32U]
static bool test_and_set_bit(u32 nr, unsigned long *map) {{
    bool was = map[nr / 32U] >> (nr % 32U) & 1UL;
    map[nr / 32U] |= 1UL << (nr % 32U);
    return was;
}}
{other_cmds}
{since_615}
{declare_interest}
{cmd_since_615}
{ioctl}
static long kms_ioctl(struct nv_rs_modeset_file *f, u32 cmd, void *params, u32 size) {{
    struct file file = {{ .private_data = f }};
    struct nv_rs_kms_ioctl_params p = {{ .address = (u64)(uintptr_t)params, .size = size, .cmd = cmd }};
    return nv_rs_modeset_ioctl(&file, NV_RS_KMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&p);
}}

typedef unsigned __poll_t;
typedef int poll_table;
#define EPOLLERR 8U
#define EPOLLIN 1U
#define EPOLLRDNORM 64U
#define poll_wait(file, wq, wait) ((void)(wait))
{poll}

static void expect_event(struct nv_rs_modeset_file *f, u32 handle, u32 id) {{
    struct file file = {{ .private_data = f }};
    u32 cmd = f->abi == NV_RS_KMS_CLIENT_580 ? 32U : 31U;
    u32 ev[12], expected[12] = {{ 0xaaaaaaaaU, 0xaaaaaaaaU }};

    if (handle) {{
        expected[2] = 1U; /* valid */
        expected[6] = handle; /* event union at params +24 */
        expected[7] = f->abi == NV_RS_KMS_CLIENT_620 ? id : 1U;
        expected[8] = f->abi == NV_RS_KMS_CLIENT_620 ? 0U : id;
    }}
    assert(nv_rs_modeset_poll(&file, NULL) == (handle ? EPOLLIN | EPOLLRDNORM : 0U));
    memset(ev, 0xaa, sizeof(ev));
    assert(kms_ioctl(f, cmd, ev, sizeof(ev)) == 0);
    assert(memcmp(ev, expected, sizeof(ev)) == 0);
}}

static struct nv_rs_modeset_file *race_file;
static const char *race_version;
static bool race_copy_fails;
static long race_rc;
/* While an ALLOC_DEVICE copies its reply: FREE_DEVICE of its device, then a second ALLOC_DEVICE. */
static void race_free_and_alloc(void) {{
    u8 buf[1024] = {{0}};
    struct nv_rs_kms_ioctl_params p = {{ .address = (u64)(uintptr_t)buf, .size = sizeof(buf) }};
    struct nv_rs_kms_alloc_device_req_head *req = (void *)buf;
    int outer = fail_copy_to_user;

    race_file->devices[0].in_use = false;
    race_file->devices[0].kms_dev = NULL;
    memcpy(req->version_string, race_version, strlen(race_version));
    fail_copy_to_user = race_copy_fails;
    race_rc = nv_rs_modeset_alloc_device(race_file, &p);
    fail_copy_to_user = outer;
}}
/* What happens to the displays of the device's GPU while an ALLOC_DEVICE copies its reply: a plug of display 4, the
 * unplug of it, whose mask is empty, and coalesced plugs of displays 1 and 8. */
static const u32 early_masks[] = {{ 4U, 0U, 9U }};
static u32 num_changes;
static void changes_during_reply(void) {{
    for (u32 i = 0; i < num_changes; i++)
        nv_rs_modeset_broadcast_hotplug_event(0x10U, early_masks[i % 3U]);
    assert(race_file->ev_head == race_file->ev_tail);
}}
/* A failed 620 call, then a 580 one, while the first 620 reply is still being copied. */
static void race_failed_620_then_580(void) {{
    race_version = "620.73.04";
    race_copy_fails = true;
    race_free_and_alloc();
    assert(race_rc == -EFAULT);
    race_version = "580.178.04";
    race_copy_fails = false;
    race_free_and_alloc();
}}

int main(void) {{
    struct nv_rs_modeset_file f;
    u8 buf[1024];
    struct nv_rs_kms_ioctl_params p = {{ .address = (u64)(uintptr_t)buf, .size = sizeof(buf) }};
    struct nv_rs_kms_alloc_device_req_head *req = (void *)buf;
    struct nv_rs_kms_alloc_device_reply_head *rep = (void *)(buf + NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET);

    /* 1. Enumerated GPU 0 with unretired retained session (-EBUSY): MUST fail -EBUSY,
     * NOT publish slot->in_use or write STATUS_SUCCESS / num_disps=0! */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    memset(buf, 0xaa, sizeof(buf));
    req->rm_device_id = 0U;
    req->mig_device = 0U;
    mock_open_rc = -EBUSY;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EBUSY);
    assert(!f.devices[0].in_use);
    assert(rep->status == 0xaaaaaaaaU);

    /* 1b. The GPU's removal began after the open: the device is not published (-ENODEV), no reply is written. */
    mock_open_rc = 0;
    mock_removing = true;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENODEV);
    assert(!f.devices[0].in_use);
    assert(rep->status == 0xaaaaaaaaU);
    mock_removing = false;

    /* 2. Once retained session retires (mock_open_rc=0), ALLOC_DEVICE succeeds with real GPU! */
    mock_open_rc = 0;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(f.devices[0].in_use && f.devices[0].kms_dev == &mock_dev_phys);
    assert(rep->status == NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS && rep->num_disps == 1U);

    /* 3. Nonzero rm_device_id on an unanswered sole GPU fails closed (-ENODATA),
     * while count == 0 (headless/QEMU) keeps virtual_display fallback intact! */
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 1U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENODATA);
    assert(!f.devices[1].in_use);

    mock_gpu_count = 0U;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 1U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(f.devices[1].in_use && f.devices[1].kms_dev == &mock_dev_virt);
    assert(rep->status == NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS && rep->num_disps == 1U);

    virtual_display = false;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 2U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(f.devices[2].in_use && f.devices[2].kms_dev == NULL && rep->num_disps == 0U);
    mock_gpu_count = 1U;

    /* Failed first 620 allocation unlatches; a later 580 allocation may proceed. */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    memset(buf, 0, sizeof(buf));
    memcpy(req->version_string, "620.73.04", 9);
    req->rm_device_id = 0U;
    fail_copy_to_user = 1;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EFAULT);
    fail_copy_to_user = 0;
    assert(!f.devices[0].in_use);
    assert(!f.abi_replies && f.abi == NV_RS_KMS_CLIENT_580);
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(!f.abi_replies && f.abi_committed && f.abi == NV_RS_KMS_CLIENT_580);

    /* A committed 620 latch survives last FREE_DEVICE and a later failed allocation. */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    memset(buf, 0, sizeof(buf));
    memcpy(req->version_string, "620.73.04", 9);
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(!f.abi_replies && f.abi_committed && f.abi == NV_RS_KMS_CLIENT_620);
    f.devices[0].in_use = false;
    f.devices[0].kms_dev = NULL;
    fail_copy_to_user = 1;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EFAULT);
    fail_copy_to_user = 0;
    assert(!f.devices[0].in_use);
    assert(!f.abi_replies && f.abi_committed && f.abi == NV_RS_KMS_CLIENT_620);
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EINVAL);

    /* A reply being copied holds its ABI, whatever happens to its device meanwhile: a failed
     * allocation does not drop it and one of the other ABI is refused. */
    race_file = &f;
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    memset(buf, 0, sizeof(buf));
    memcpy(req->version_string, "620.73.04", 9);
    during_copy_to_user = race_failed_620_then_580;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(race_rc == -EINVAL);
    assert(!f.abi_replies && f.abi_committed && f.abi == NV_RS_KMS_CLIENT_620);

    /* The first call fails, the one inside it succeeded: the ABI stays. */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    race_version = "620.73.04";
    race_copy_fails = false;
    during_copy_to_user = race_free_and_alloc;
    fail_copy_to_user = 1;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EFAULT && race_rc == 0);
    assert(!f.abi_replies && f.abi_committed && f.abi == NV_RS_KMS_CLIENT_620);

    /* Both fail: the last one out drops it. */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    race_copy_fails = true;
    during_copy_to_user = race_free_and_alloc;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EFAULT && race_rc == -EFAULT);
    assert(!f.abi_replies && !f.abi_committed && f.abi == NV_RS_KMS_CLIENT_580);
    fail_copy_to_user = 0;

    /* Event interest declared before the first ALLOC_DEVICE: a hotplug is queued for a client of
     * every release, and GET_NEXT_EVENT returns struct NvKmsEvent of that release. Its union starts
     * at +8 of the event (params +24): deviceHandle, dispHandle (none since 620), dpyId. */
    {{
        static const struct {{ const char *version; u32 abi; u32 event[8]; }} releases[] = {{
            {{ "580.178.04", NV_RS_KMS_CLIENT_580, {{ 0U, 0U, 1U, 1U, 4U }} }},
            {{ "615.71.09", NV_RS_KMS_CLIENT_615, {{ 0U, 0U, 1U, 1U, 4U }} }},
            {{ "620.73.04", NV_RS_KMS_CLIENT_620, {{ 0U, 0U, 1U, 4U }} }},
            {{ "621.73.03", NV_RS_KMS_CLIENT_620, {{ 0U, 0U, 1U, 4U }} }},
        }};
        u8 ev[NV_RS_KMS_GET_NEXT_EVENT_SIZE];
        u32 interest[2];
        u32 r;

        nv_rs_modeset_open_files = &f;
        for (r = 0; r < 4U; r++) {{
            bool since_615 = releases[r].abi != NV_RS_KMS_CLIENT_580;
            u32 next = since_615 ? 31U : 32U, declare = since_615 ? 32U : 33U;

            memset(&f, 0, sizeof(f));
            f.next_handle = 1U;
            /* 615 added event type 6. The file has no release yet: only the command tells it. */
            interest[0] = 0x40U;
            assert(kms_ioctl(&f, declare, interest, sizeof(interest)) == (since_615 ? 0 : -EINVAL));
            assert(f.event_interest_mask == (since_615 ? 0x40U : 0U));
            interest[0] = 1U;
            assert(kms_ioctl(&f, declare, interest, sizeof(interest)) == 0);
            assert(f.event_interest_mask == 1U);
            memset(ev, 0xaa, sizeof(ev));
            assert(kms_ioctl(&f, next, ev, sizeof(ev)) == 0 && ev[8] == 0U);
            assert(f.abi == NV_RS_KMS_CLIENT_580 && !f.abi_committed);
            memset(buf, 0, sizeof(buf));
            strcpy(req->version_string, releases[r].version);
            assert(kms_ioctl(&f, NV_RS_KMS_CMD_ALLOC_DEVICE, buf, sizeof(buf)) == 0);
            assert(f.abi == releases[r].abi);
            /* The release is known now: the number is the client's, whatever the size. */
            interest[0] = 2U;
            assert(kms_ioctl(&f, 32U, interest, sizeof(interest)) == (since_615 ? 0 : -EINVAL));
            assert(f.event_interest_mask == (since_615 ? 2U : 1U));
            interest[0] = 1U;
            assert(kms_ioctl(&f, declare, interest, sizeof(interest)) == 0);
            /* Only 620 dropped subDeviceMask, the word after deviceHandle. */
            assert(rep->device_handle == 1U);
            assert(((u32 *)rep)[2] == (releases[r].abi == NV_RS_KMS_CLIENT_620 ? 2U : 1U));
            nv_rs_modeset_broadcast_hotplug_event(0x10U, 4U);
            assert(f.ev_head != f.ev_tail);
            memset(ev, 0xaa, sizeof(ev));
            assert(kms_ioctl(&f, next, ev, sizeof(ev)) == 0);
            assert(ev[8] == 1U && memcmp(ev + 16, releases[r].event, 32) == 0);
            assert(f.ev_head == f.ev_tail);
            expect_event(&f, 0U, 0U);

            /* A partially read mask still owns its slot. Fill the ring and try one more
             * plug after the first read. Only that last plug should be dropped. */
            nv_rs_modeset_broadcast_hotplug_event(0x10U, 0xffffffffU);
            for (u32 i = 0; i < NV_RS_KMS_EVENT_QUEUE_CAP - 2U; i++)
                nv_rs_modeset_broadcast_hotplug_event(0x10U, 0U);
            expect_event(&f, 1U, 1U);
            nv_rs_modeset_broadcast_hotplug_event(0x10U, 4U);
            for (u32 i = 1; i < 32U; i++)
                expect_event(&f, 1U, 1U << i);
            for (u32 i = 0; i < NV_RS_KMS_EVENT_QUEUE_CAP - 2U; i++)
                expect_event(&f, 1U, 0U);
            expect_event(&f, 0U, 0U);
        }}

        /* Every change before the reply has reached the client is queued with the reply, in order, and none when the
         * reply fails: no event names a handle that the client never got. Past the queue's end they are dropped, as
         * later ones are. */
        for (r = 0; r < 8U; r++) {{
            static const u32 changes[] = {{ 1U, 2U, 3U, NV_RS_KMS_EVENT_QUEUE_CAP + 1U }};
            const u32 capacity = NV_RS_KMS_EVENT_QUEUE_CAP - 1U;
            bool fails = r & 1U;
            u32 queued, i;

            memset(&f, 0, sizeof(f));
            f.next_handle = 1U;
            f.event_interest_mask = 1U;
            memset(buf, 0, sizeof(buf));
            strcpy(req->version_string, "620.73.04");
            num_changes = changes[r / 2U];
            queued = fails ? 0U : num_changes < capacity ? num_changes : capacity;
            during_copy_to_user = changes_during_reply;
            fail_copy_to_user = fails;
            assert(nv_rs_modeset_alloc_device(&f, &p) == (fails ? -EFAULT : 0));
            fail_copy_to_user = 0;
            assert(f.ev_tail == queued);
            for (i = 0; i < queued; i++) {{
                if (i % 3U == 2U) {{
                    expect_event(&f, 1U, 1U);
                    expect_event(&f, 1U, 8U);
                }} else {{
                    expect_event(&f, 1U, early_masks[i % 3U]);
                }}
            }}
            expect_event(&f, 0U, 0U);
        }}
    }}

    /* RM's deviceInstance decides where it answers: instance 3 is the GPU at
     * enumeration index 0, and index 0 no longer names it by position.
     * Verified physical opens require a pinned attachment (rm_open == true). */
    during_copy_to_user = NULL;
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    virtual_display = true;
    mock_dev_phys.rm_open = true;
    mock_dev_phys.h_client = 0xc1d00099U;
    mock_dev_phys2.rm_open = true;
    mock_dev_phys2.h_client = 0xc1d00099U;
    mock_rm_answer_mask = 0x1U;
    mock_rm_inst[0] = 3U;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 3U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(f.devices[0].in_use && f.devices[0].kms_dev == &mock_dev_phys);
    assert(f.devices[0].rm_device_id == 3U);
    assert(mock_root_live == 0);

    /* Unpinned client-bearing device (rm_open == false && h_client != 0) is
     * rejected (-ENODEV) on both RM-matched opens and sole-GPU -ENODATA opens. */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    mock_dev_phys.rm_open = false;
    mock_dev_phys.h_client = 0xc1d00099U;
    mock_closed_count = 0;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 3U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENODEV);
    assert(!f.devices[0].in_use && mock_closed_count == 1 && mock_root_live == 0);

    mock_rm_answer_mask = 0U;
    mock_closed_count = 0;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENODEV);
    assert(!f.devices[0].in_use && mock_closed_count == 1 && mock_root_live == 0);

    /* Invalid RM 0x00000205 response (out-of-range deviceInstance >= 32) on a
     * sole-GPU ALLOC_DEVICE(0) fails closed with -EPROTO instead of masquerading
     * as -ENODATA and reaching the clientless SD-242 enumeration fallback. */
    mock_dev_phys.rm_open = false;
    mock_dev_phys.h_client = 0U;
    mock_rm_answer_mask = 0x1U;
    mock_rm_inst[0] = NV_RS_KMS_MAX_GPUS;
    mock_closed_count = 0;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EPROTO);
    assert(!f.devices[0].in_use && mock_closed_count == 0 && mock_root_live == 0);

    mock_dev_phys.rm_open = true;
    mock_dev_phys.h_client = 0xc1d00099U;
    mock_rm_inst[0] = 3U;

    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENOENT);
    assert(!f.devices[1].in_use && mock_root_live == 0);

    virtual_display = false;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENOENT);
    assert(!f.devices[1].in_use && mock_root_live == 0);

    /* Sole-GPU -ENODATA fallback that attaches to RM during open and discovers
     * RM actually assigned deviceInstance = 1 (not 0) fails closed (-ENODEV)
     * rather than publishing an ownership key 0 that disagrees with the live session. */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    mock_gpu_count = 1U;
    mock_gpu_ids[0] = 0x10U;
    mock_rm_answer_mask = 0U;
    mock_dev_phys.rm_open = false;
    mock_dev_phys.h_client = 0U;
    mock_closed_count = 0;
    on_kms_open_device = attach_sole_gpu_as_inst1_during_open;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENODEV);
    on_kms_open_device = NULL;
    assert(!f.devices[0].in_use && mock_closed_count == 1 && mock_root_live == 0);
    mock_dev_phys.rm_open = true;
    mock_dev_phys.h_client = 0xc1d00099U;

    /* Root-client allocation failures (both non-zero status and rc == 0 with
     * zero handle) fail ALLOC_DEVICE with -EIO rather than falling back to
     * positional enumeration. */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    mock_gpu_count = 2U;
    mock_gpu_ids[0] = 0x10U;
    mock_gpu_ids[1] = 0x20U;
    mock_rm_answer_mask = 0x3U;
    mock_rm_inst[0] = 1U;
    mock_rm_inst[1] = 0U;
    mock_alloc_root_rc = 0x1fU;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EIO);
    assert(!f.devices[0].in_use && mock_root_live == 0);
    mock_alloc_root_rc = 0U;
    mock_alloc_root_zero_handle = true;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EIO);
    assert(!f.devices[0].in_use && mock_root_live == 0);
    mock_alloc_root_zero_handle = false;

    /* Mixed-answer state: GPU 0 answers (inst = 3) while GPU 1 fails 0x205.
     * Requesting rm_device_id = 1 must NOT open GPU 1 by position or publish a
     * nonphysical ownership handle; it fails closed (-ENOENT) and frees the root client. */
    mock_rm_answer_mask = 0x1U;
    mock_rm_inst[0] = 3U;
    virtual_display = false;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 1U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENOENT);
    assert(!f.devices[0].in_use && mock_root_live == 0);

    /* No GPU answers and there are two: every requested id (both < count and
     * >= count, even with virtual_display enabled) fails closed with -ENODATA. */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    virtual_display = true;
    mock_rm_answer_mask = 0U;
    for (u32 id = 0U; id < 4U; id++) {{
        memset(buf, 0, sizeof(buf));
        req->rm_device_id = id;
        assert(nv_rs_modeset_alloc_device(&f, &p) == -ENODATA);
        assert(!f.devices[0].in_use && mock_root_live == 0);
    }}
    virtual_display = false;

    /* Intervening RM attachment churn between temporary lookup and pinning open:
     * lookup sees GPU 0x10 as instance 1, then churn moves GPU 0x10 to instance 0
     * before kms_open_device pins it -> re-verification closes the device and
     * fails with -ENODEV rather than publishing a stale ownership key. */
    mock_dev_phys.h_client = 0xc1d00099U;
    mock_dev_phys.perm_rm_inst_latched = false;
    mock_rm_answer_mask = 0x3U;
    mock_rm_inst[0] = 1U;
    mock_rm_inst[1] = 0U;
    mock_closed_count = 0;
    on_kms_open_device = churn_rm_inst_during_open;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 1U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENODEV);
    on_kms_open_device = NULL;
    assert(!f.devices[0].in_use && mock_closed_count == 1 && mock_root_live == 0);

    /* Reopen without an RM client on an RM-matched GPU fails closed (-ENODEV)
     * rather than returning an unverified clientless device. */
    mock_dev_phys.h_client = 0U;
    mock_rm_answer_mask = 0x3U;
    mock_rm_inst[0] = 1U;
    mock_rm_inst[1] = 0U;
    mock_closed_count = 0;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 1U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -ENODEV);
    assert(!f.devices[0].in_use && mock_closed_count == 1 && mock_root_live == 0);
    mock_dev_phys.h_client = 0xc1d00099U;

    /* Real 0x00000205 response decoding + kms_resolve_rm_device_instance:
     * reversed 2-GPU instances ([1, 0]) and non-zero subDeviceInstance decode
     * accurately, out-of-range deviceInstance (>= 32) is rejected, and a failed
     * second query during display-session init fails with -ENODATA rather than
     * falling back to PCI enumeration order (which would bind GPU 0x20!). */
    {{
        u32 resolved_inst = 0xdeadU, resolved_sub = 0xdeadU;

        mock_rm_answer_mask = 0x3U;
        mock_rm_inst[0] = 1U;
        mock_rm_sub_inst[0] = 2U;
        mock_rm_inst[1] = 0U;
        mock_rm_sub_inst[1] = 0U;
        assert(kms_resolve_rm_device_instance(0xc1d00099U, 0x10U,
                                              &resolved_inst, &resolved_sub) == 0);
        assert(resolved_inst == 1U && resolved_sub == 2U);
        mock_rm_inst[0] = NV_RS_KMS_MAX_GPUS;
        assert(kms_resolve_rm_device_instance(0xc1d00099U, 0x10U,
                                              &resolved_inst, &resolved_sub) == -EPROTO);
        mock_rm_inst[0] = 1U;
        mock_rm_sub_inst[0] = 0U;
        mock_rm_answer_mask = 0x2U; /* GPU 0x10 fails its second 0x205 query */
        resolved_inst = 99U;
        assert(kms_resolve_rm_device_instance(0xc1d00099U, 0x10U,
                                              &resolved_inst, &resolved_sub) == -ENODATA);
        assert(resolved_inst == 99U);
    }}

    /* Degraded live KMS device with rm_open == true && h_client == 0U whose
     * perm_rm_inst was latched from enumeration index 0 on GPU 0x10 (true RM
     * instance 1) must be ignored by kms_live_gpu_id_for_rm_instance so
     * ALLOC_DEVICE(0) asks RM and opens GPU 0x20 (true RM instance 0). */
    mock_dev_phys.refcount = 1U;
    mock_dev_phys.rm_open = true;
    mock_dev_phys.h_client = 0U;
    mock_dev_phys.perm_rm_inst_latched = true;
    mock_dev_phys.perm_rm_inst = 0U;
    nv_rs_kms_devices = &mock_dev_phys;
    mock_rm_answer_mask = 0x3U;
    mock_rm_inst[0] = 1U;
    mock_rm_inst[1] = 0U;
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 0U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(f.devices[0].in_use && f.devices[0].kms_dev == &mock_dev_phys2);
    assert(f.devices[0].gpu_id == 0x20U && mock_root_live == 0);
    nv_rs_kms_devices = NULL;
    mock_dev_phys.refcount = 0U;
    mock_dev_phys.rm_open = true;

    /* Already-live KMS device with pinned rm_open + h_client + latched perm_rm_inst:
     * opening a handle reuses it without needing a temporary RM root client. */
    mock_dev_phys.refcount = 1U;
    mock_dev_phys.rm_open = true;
    mock_dev_phys.h_client = 0xc1d00099U;
    mock_dev_phys.perm_rm_inst_latched = true;
    mock_dev_phys.perm_rm_inst = 3U;
    nv_rs_kms_devices = &mock_dev_phys;
    mock_alloc_root_rc = 0x1fU;
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 3U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(f.devices[0].in_use && f.devices[0].kms_dev == &mock_dev_phys);
    mock_alloc_root_rc = 0U;
    nv_rs_kms_devices = NULL;
    mock_dev_phys.refcount = 0U;
    mock_dev_phys.rm_open = true;
    mock_dev_phys.h_client = 0xc1d00099U;
    mock_dev_phys2.rm_open = true;
    mock_dev_phys2.h_client = 0xc1d00099U;
    mock_dev_phys.perm_rm_inst_latched = false;
    mock_dev_phys2.perm_rm_inst_latched = false;
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;

    /* Same-file cross-GPU conflict: if a slot for rm_device_id = 1 was bound
     * to GPU 0x20, a second ALLOC_DEVICE for rm_device_id = 1 on the same file
     * after RM renumbered (mapping 1 -> 0x10) is rejected with -EINVAL so one
     * file never aliases two GPUs under one id. */
    mock_rm_answer_mask = 0x3U;
    mock_rm_inst[0] = 0U;
    mock_rm_inst[1] = 1U;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 1U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(f.devices[0].in_use && f.devices[0].gpu_id == 0x20U);
    mock_rm_inst[0] = 1U;
    mock_rm_inst[1] = 0U;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 1U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == -EINVAL);
    assert(!f.devices[1].in_use && mock_root_live == 0);

    /* Unconfirmed temporary root-client FREE retries 8 times and retains the
     * handle on nv_rs_retained_session_list rather than leaking it untracked. */
    memset(&f, 0, sizeof(f));
    f.next_handle = 1U;
    mock_fail_root_free = true;
    mock_root_free_attempts = 0;
    nv_rs_retained_session_list = NULL;
    memset(buf, 0, sizeof(buf));
    req->rm_device_id = 1U;
    assert(nv_rs_modeset_alloc_device(&f, &p) == 0);
    assert(mock_root_free_attempts == 8);
    assert(nv_rs_retained_session_list != NULL && nv_rs_retained_session_list->h_client == 0xc1d00001U);
    free(nv_rs_retained_session_list);
    nv_rs_retained_session_list = NULL;
    mock_fail_root_free = false;
    mock_root_live = 0;
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "alloc_dev_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "alloc_device_propagates_open_error", cwd=tmp)

        init_disp_harness = f"""
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef long long ktime_t;
#define __iomem
#define PAGE_SIZE 4096U
#define NV_RS_KMS_MAX_GPUS 32U
#define NV_RS_KMS_MAX_HEADS 4U
{init_disp_macros}

static inline ktime_t ktime_get(void) {{ return 0; }}
static inline ktime_t ktime_sub(ktime_t a, ktime_t b) {{ return a - b; }}
static inline long long ktime_to_ms(ktime_t t) {{ return t; }}
static inline void mock_noop_log(const char *fmt, ...) {{ (void)fmt; }}
#define pr_info(...) mock_noop_log(__VA_ARGS__)
#define pr_warn(...) mock_noop_log(__VA_ARGS__)
static inline int kms_fail(int rc, const char *fmt, ...) {{ (void)fmt; return rc; }}
static u32 readl(const void *p) {{ (void)p; return 0U; }}

struct nv_rs_modeset_dma_buf {{ u64 dma_addr, size; void *cpu_va; }};
struct nv0073_get_num_heads_params {{ u32 sub_device_instance, num_heads; }};
struct nvdisp_dma_ch_alloc_params {{ u32 channel_instance, h_object_buffer; u64 p_control; }};
struct nvdisp_pio_ch_alloc_params {{ u32 channel_instance; }};
struct nv_rs_kms_head_state {{
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
    u32 crc_notifier_ctxdma;
    bool crc_notifier_ready;
}};
struct nv_rs_kms_gpu_caps {{
    u32 core_channel_class, window_channel_class, cursor_channel_class;
    u32 disp_class, sf_user_class, max_heads;
    u8 display_present;
}};
struct nv_rs_kms_device {{
    u32 gpu_id, h_client, num_heads, boot_display_mask;
    void *disp_bar0;
    bool notify_ready, core_ch_ready, hw_channels_ready, rm_disp_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf notify_pb, core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_gpu_caps caps;
}};

static bool mock_205_answers = false;
static u32 mock_205_inst = 3U;
static u32 mock_205_sub_inst = 1U;
static bool mock_free_confirmed = true;
static int free_root_calls = 0;
static int alloc_0080_calls = 0;
static u32 last_0080_inst = 0xffffffffU;
static int alloc_2080_calls = 0;
static u32 last_2080_sub_inst = 0xffffffffU;

static u32 kms_find_device_instance(u32 gpu_id) {{ (void)gpu_id; return 0U; }}
static void kms_restore_disp_instmem(struct nv_rs_kms_device *dev) {{ (void)dev; }}
static u32 kms_rm_alloc_root(u32 *out) {{ *out = 0xc1d00077U; return 0U; }}
static u32 kms_rm_control(u32 h_client, u32 h_obj, u32 cmd, void *params, u32 size) {{
    if (cmd == 0x00000205U && h_obj == h_client && size == 32U) {{
        u32 *words = (u32 *)params;
        if (!mock_205_answers)
            return 0x1fU;
        words[2] = mock_205_inst;
        words[3] = mock_205_sub_inst;
        return 0U;
    }}
    if (cmd == NV0073_CMD_SYSTEM_GET_NUM_HEADS) {{
        struct nv0073_get_num_heads_params *hp = params;
        hp->num_heads = 1U;
        return 0U;
    }}
    return 0U;
}}
static bool kms_rm_free_confirmed(u32 h_client, u32 h_parent, u32 h_obj) {{
    assert(h_client == 0xc1d00077U && h_parent == 0U && h_obj == 0xc1d00077U);
    free_root_calls++;
    return mock_free_confirmed;
}}
static u32 kms_rm_alloc(u32 h_client, u32 h_parent, u32 h_new, u32 h_class, void *params) {{
    (void)h_client; (void)h_parent; (void)h_new;
    if (h_class == 0x0080U) {{
        alloc_0080_calls++;
        memcpy(&last_0080_inst, params, sizeof(last_0080_inst));
    }} else if (h_class == 0x2080U) {{
        alloc_2080_calls++;
        memcpy(&last_2080_sub_inst, params, sizeof(last_2080_sub_inst));
    }}
    return 0U;
}}
static u32 kms_rm_alloc_sized(u32 c, u32 p, u32 n, u32 cl, void *pr, u32 sz) {{
    (void)c; (void)p; (void)n; (void)cl; (void)pr; (void)sz;
    return 0U;
}}
static void kms_register_hotplug_event(u32 c) {{ (void)c; }}
static u32 kms_get_boot_displays(u32 c) {{ (void)c; return 0U; }}
static void ca_capture_boot_route(struct nv_rs_kms_device *d, u32 h) {{ (void)d; (void)h; }}
static bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *d) {{ (void)d; return false; }}
static void kms_push_notifier_addr_c9(struct nv_rs_kms_device *d, u64 a) {{ (void)d; (void)a; assert(0); }}
static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *b, u32 *p, u32 n) {{
    (void)c; (void)b; (void)p; (void)n;
    return false;
}}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *b, u32 *p, u32 m, u32 d) {{
    (void)b; (void)p; (void)m; (void)d;
}}
static void nvdisp_pb_kickoff(void *c, u32 p) {{ (void)c; (void)p; }}
static bool nvdisp_pb_wait_idle(void *c, u32 t) {{ (void)c; (void)t; return true; }}
static int nv_rs_modeset_dma_alloc(u32 g, u64 s, struct nv_rs_modeset_dma_buf *b) {{
    (void)g; (void)s; (void)b;
    return -ENOMEM;
}}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{ (void)b; }}
static int nv_rs_modeset_gsp_register_mem(u32 g, u32 c, u32 d, u32 m, u32 cl, u64 a, u64 s, u32 k, u32 f) {{
    (void)g; (void)c; (void)d; (void)m; (void)cl; (void)a; (void)s; (void)k; (void)f;
    return 0;
}}
static int nv_rs_modeset_gsp_alloc_ctxdma(u32 g, u32 c, u32 d, u32 sd, u32 ct, u32 m, u32 f, u64 o, u64 l) {{
    (void)g; (void)c; (void)d; (void)sd; (void)ct; (void)m; (void)f; (void)o; (void)l;
    return 0;
}}
static u32 nv_rs_modeset_gsp_bind_ctxdma(u32 g, u32 c, u32 ch, u32 ct) {{
    (void)g; (void)c; (void)ch; (void)ct;
    return 0U;
}}

{init_disp_query}
{extract_function(src, "static u32 kms_register_sysmem_ctxdma(")}
{init_disp_fn}

int main(void) {{
    struct nv_rs_kms_device dev;

    /* 1. Failed 0x00000205 query with confirmed root FREE aborts before 0x0080
     *    allocation (never substituting enum_inst 0) and clears dev.h_client. */
    memset(&dev, 0, sizeof(dev));
    dev.gpu_id = 0x10U;
    mock_205_answers = false;
    mock_free_confirmed = true;
    kms_init_rm_display_session(&dev);
    assert(alloc_0080_calls == 0 && alloc_2080_calls == 0);
    assert(!dev.rm_disp_ready && free_root_calls == 1 && dev.h_client == 0U);

    /* 2. Out-of-range 0x00000205 deviceInstance (>= 32) with unconfirmed root
     *    FREE aborts before 0x0080 and keeps dev.h_client non-zero so device
     *    teardown retries/retains the root client instead of leaking it. */
    memset(&dev, 0, sizeof(dev));
    dev.gpu_id = 0x10U;
    mock_205_answers = true;
    mock_205_inst = NV_RS_KMS_MAX_GPUS;
    mock_free_confirmed = false;
    free_root_calls = 0;
    kms_init_rm_display_session(&dev);
    assert(alloc_0080_calls == 0 && alloc_2080_calls == 0);
    assert(!dev.rm_disp_ready && free_root_calls == 1 && dev.h_client == 0xc1d00077U);

    /* 3. Valid 0x00000205 answer binds 0x0080/0x2080 to RM's authoritative
     *    deviceInstance = 3 / subDeviceInstance = 1 rather than enum_inst = 0. */
    memset(&dev, 0, sizeof(dev));
    dev.gpu_id = 0x10U;
    mock_205_inst = 3U;
    mock_205_sub_inst = 1U;
    free_root_calls = 0;
    kms_init_rm_display_session(&dev);
    assert(alloc_0080_calls == 1 && last_0080_inst == 3U);
    assert(alloc_2080_calls == 1 && last_2080_sub_inst == 1U);
    assert(dev.rm_disp_ready && dev.h_client == 0xc1d00077U && free_root_calls == 0);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            init_probe = Path(tmp) / "init_disp_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", init_probe],
                input=init_disp_harness,
                text=True,
                check=True,
            )
            self._run_probe(init_probe, "init_rm_display_session_uses_rm_instance", cwd=tmp)

    def test_permission_grant_latches_rm_instance_and_checks_gpu_id(self) -> None:
        src = MODESET_SOURCE.read_text(encoding="utf-8")
        perm_rm_inst_fn = extract_function(src, "static int kms_device_perm_rm_inst(")
        grant_fn = extract_function(src, "static int kms_grant_permissions(")
        revoke_fn = extract_function(src, "static int kms_revoke_permissions(")
        publish_fn = (
            extract_function(src, "static void kms_settle_grant_fd(")
            + "\n"
            + extract_function(src, "static int kms_publish_perm_grant_fd(")
        )
        client_fns = "\n".join(
            extract_function(src, signature)
            for signature in (
                "static bool nv_rs_kms_client_since_615(",
                "static u32 nv_rs_kms_client_perm_bytes(",
            )
        )
        acquire_fn = extract_function(src, "static long nv_rs_modeset_acquire_permissions(")

        harness = f"""
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;

#define __user
#define NV_RS_KMS_MAX_DEVICES_PER_FILE 8U
#define NV_RS_FD_ROLE_FRESH      0
#define NV_RS_FD_ROLE_GRANT_PERM 3
#define NV_RS_FD_ROLE_RESERVING  6
#define NV_RS_KMS_CLIENT_580 0U
#define NV_RS_KMS_PERM_BYTES_580 128U
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_load_acquire(p) (*(p))
#define smp_store_release(p, v) (*(p) = (v))

typedef struct {{ int v; }} atomic_t;
static int atomic_read(const atomic_t *a) {{ return a->v; }}
static void atomic_set(atomic_t *a, int v) {{ a->v = v; }}
static int atomic_cmpxchg(atomic_t *a, int oldv, int newv) {{
    int cur = a->v;
    if (cur == oldv)
        a->v = newv;
    return cur;
}}

static int nv_rs_modeset_owner_lock;
static void mutex_lock(int *m) {{ assert(*m == 0); *m = 1; }}
static void mutex_unlock(int *m) {{ assert(*m == 1); *m = 0; }}
static int copy_from_user(void *dst, const void *src, size_t n) {{ memcpy(dst, src, n); return 0; }}
static int copy_to_user(void *dst, const void *src, size_t n) {{ memcpy(dst, src, n); return 0; }}

struct nv_rs_kms_ioctl_params {{ u64 address; u32 size; u32 cmd; }};
struct nv_rs_kms_device {{
    u32 gpu_id;
    u32 h_client;
    bool rm_open;
    bool perm_rm_inst_latched;
    u32 perm_rm_inst;
}};
struct nv_rs_kms_device_slot {{
    bool in_use;
    u32 handle;
    u32 rm_device_id;
    u32 gpu_id;
}};
struct nv_rs_modeset_file {{
    int lock;
    atomic_t fd_role;
    u32 abi;
    u32 grant_gpu_id;
    struct nv_rs_kms_device_slot devices[NV_RS_KMS_MAX_DEVICES_PER_FILE];
}};

struct file_operations {{ int unused; }};
static const struct file_operations nv_rs_modeset_fops;
struct file {{
    const struct file_operations *f_op;
    void *private_data;
}};

static struct file mock_files[4];
static struct file *fget(s32 fd) {{
    if (fd < 0 || fd >= 4 || !mock_files[fd].f_op)
        return NULL;
    return &mock_files[fd];
}}
static void fput(struct file *filp) {{ (void)filp; }}

static bool mock_rm_answers = true;
static u32 mock_rm_resolved = 3U;
static u32 mock_enum_fallback = 0U;
static int kms_rm_query_device_instance(u32 h_client, u32 gpu_id, u32 *out_inst, u32 *out_sub) {{
    (void)gpu_id; (void)out_sub;
    if (!out_inst)
        return -EINVAL;
    if (h_client == 0U || !mock_rm_answers)
        return -ENODATA;
    if (mock_rm_resolved >= 32U)
        return -EPROTO;
    *out_inst = mock_rm_resolved;
    return 0;
}}
static int kms_find_device_instance_strict(u32 gpu_id, u32 *out_inst) {{
    (void)gpu_id;
    *out_inst = mock_enum_fallback;
    return 0;
}}

static u32 last_grant_rm_dev = 0xffffffffU;
static u64 last_grant_file_id = 0U;
static u32 last_revoke_rm_dev = 0xffffffffU;
static u32 last_acquire_handle = 0U;

static int nv_rs_nvkms_perm_grant(u64 owner_id, u32 owner_dev_handle, u32 rm_dev_id,
                                  u64 grant_file_id, u32 perm_type, const u8 *payload,
                                  u8 from_sub_owner) {{
    (void)owner_id; (void)owner_dev_handle; (void)perm_type; (void)payload; (void)from_sub_owner;
    assert(nv_rs_modeset_owner_lock == 1);
    last_grant_rm_dev = rm_dev_id;
    last_grant_file_id = grant_file_id;
    return 0;
}}
static int nv_rs_nvkms_perm_revoke(u64 owner_id, u32 rm_dev_id, u32 type_mask, u32 dpy_mask) {{
    (void)owner_id; (void)type_mask; (void)dpy_mask;
    assert(nv_rs_modeset_owner_lock == 1);
    last_revoke_rm_dev = rm_dev_id;
    return 0;
}}
static int nv_rs_nvkms_perm_grant_rm_dev(u64 grant_file_id, u32 *out_rm_dev) {{
    assert(grant_file_id == last_grant_file_id);
    *out_rm_dev = last_grant_rm_dev;
    return 0;
}}
static int nv_rs_nvkms_validate_acquire_permissions(u64 addr, u32 sz, bool since_615, u32 dev_h, s32 gfd) {{
    (void)addr; (void)dev_h; (void)gfd;
    assert(sz == (since_615 ? 28U : 140U));
    return 0;
}}
static int nv_rs_nvkms_perm_acquire(u64 acq_id, u32 dev_h, u32 rm_dev_id, u64 grant_id,
                                    u32 *out_type, u8 *out_payload, u64 *out_tok) {{
    (void)acq_id; (void)rm_dev_id; (void)grant_id;
    last_acquire_handle = dev_h;
    *out_type = 2U;
    memset(out_payload, 0, 128);
    memset(out_payload, 0x5a, 16);
    *out_tok = 77U;
    return 0;
}}
static void nv_rs_nvkms_perm_rollback(u64 acq_id, u32 dev_h, u64 grant_id, u64 tok) {{
    (void)acq_id; (void)dev_h; (void)grant_id; (void)tok;
}}
static int nv_rs_nvkms_perm_commit(u64 grant_id, u64 tok) {{
    (void)grant_id;
    assert(tok == 77U);
    return 0;
}}

{client_fns}
{perm_rm_inst_fn}
{publish_fn}
{grant_fn}
{revoke_fn}
{acquire_fn}

int main(void) {{
    struct nv_rs_kms_device dev_a = {{ .gpu_id = 0x10U, .h_client = 0xc1d00001U }};
    struct nv_rs_modeset_file grant_file = {{ 0 }};
    struct nv_rs_modeset_file wrong_gpu_acquirer = {{ 0 }};
    struct nv_rs_modeset_file right_gpu_acquirer = {{ 0 }};
    u8 acq_buf[140];
    struct nv_rs_kms_ioctl_params acq_p = {{ .address = (u64)(uintptr_t)acq_buf, .size = sizeof(acq_buf) }};
    s32 gfd = 1;

    mock_files[1].f_op = &nv_rs_modeset_fops;
    mock_files[1].private_data = &grant_file;

    /* 0. A query that fails on a client (or on a device that attached to RM and
     * lost its client: rm_open && h_client == 0) refuses the operation and latches
     * nothing; only a pure clientless software device (!rm_open) keeps the enumeration index. */
    mock_rm_answers = false;
    assert(kms_grant_permissions(&dev_a, 0x99ULL, gfd, 1U, 2U) == -ENODATA);
    assert(!dev_a.perm_rm_inst_latched && last_grant_rm_dev == 0xffffffffU);
    assert(atomic_read(&grant_file.fd_role) == NV_RS_FD_ROLE_FRESH);
    mock_rm_answers = true;
    mock_rm_resolved = 32U;
    assert(kms_grant_permissions(&dev_a, 0x99ULL, gfd, 1U, 2U) == -EPROTO);
    assert(!dev_a.perm_rm_inst_latched && last_grant_rm_dev == 0xffffffffU);
    mock_rm_answers = false;
    mock_rm_resolved = 3U;
    {{
        struct nv_rs_kms_device lost_client = {{ .gpu_id = 0x20U, .rm_open = true }};
        struct nv_rs_kms_device no_client = {{ .gpu_id = 0x20U, .rm_open = false }};

        mock_enum_fallback = 1U;
        assert(kms_revoke_permissions(&lost_client, 0x99ULL, 1U, 2U) == -ENODATA);
        assert(!lost_client.perm_rm_inst_latched && last_revoke_rm_dev == 0xffffffffU);
        assert(kms_revoke_permissions(&no_client, 0x99ULL, 1U, 2U) == 0);
        assert(no_client.perm_rm_inst_latched && last_revoke_rm_dev == 1U);
    }}

    /* 1. Grant on GPU 0x10 while RM reports deviceInstance = 3 latches key 3
     * and binds grant_file->grant_gpu_id = 0x10. */
    mock_rm_answers = true;
    mock_rm_resolved = 3U;
    mock_enum_fallback = 0U;
    assert(kms_grant_permissions(&dev_a, 0x99ULL, gfd, 1U, 2U) == 0);
    assert(dev_a.perm_rm_inst_latched && dev_a.perm_rm_inst == 3U);
    assert(last_grant_rm_dev == 3U);
    assert(grant_file.grant_gpu_id == 0x10U);
    assert(atomic_read(&grant_file.fd_role) == NV_RS_FD_ROLE_GRANT_PERM);

    /* 2. Even if RM 0x00000205 later stops answering (where a fresh lookup would
     * fall back to enumeration index 0), revoke still addresses latched key 3! */
    mock_rm_answers = false;
    assert(kms_revoke_permissions(&dev_a, 0x99ULL, 1U, 2U) == 0);
    assert(last_revoke_rm_dev == 3U);

    /* 3. An acquirer whose slot has rm_device_id = 3 but was bound to GPU 0x20
     * via positional fallback cannot acquire GPU 0x10's grant (-EINVAL). */
    wrong_gpu_acquirer.devices[0].in_use = true;
    wrong_gpu_acquirer.devices[0].handle = 5U;
    wrong_gpu_acquirer.devices[0].rm_device_id = 3U;
    wrong_gpu_acquirer.devices[0].gpu_id = 0x20U;
    memset(acq_buf, 0, sizeof(acq_buf));
    memcpy(acq_buf, &gfd, sizeof(gfd));
    assert(nv_rs_modeset_acquire_permissions(&wrong_gpu_acquirer, &acq_p) == -EINVAL);
    assert(last_acquire_handle == 0U);

    /* 4. An acquirer whose slot matches both rm_device_id = 3 and gpu_id = 0x10
     * succeeds and binds the permission to handle 9. */
    right_gpu_acquirer.devices[0].in_use = true;
    right_gpu_acquirer.devices[0].handle = 9U;
    right_gpu_acquirer.devices[0].rm_device_id = 3U;
    right_gpu_acquirer.devices[0].gpu_id = 0x10U;
    memset(acq_buf, 0, sizeof(acq_buf));
    memcpy(acq_buf, &gfd, sizeof(gfd));
    assert(nv_rs_modeset_acquire_permissions(&right_gpu_acquirer, &acq_p) == 0);
    assert(last_acquire_handle == 9U);

    /* 5. A client of 615 or later has the 28-byte params: its reply holds the 16 bytes of the one disp, and nothing
     * is written behind them. The 580 size is refused. */
    right_gpu_acquirer.abi = 1U;
    memset(acq_buf, 0xee, sizeof(acq_buf));
    memcpy(acq_buf, &gfd, sizeof(gfd));
    assert(nv_rs_modeset_acquire_permissions(&right_gpu_acquirer, &acq_p) == -EINVAL);
    acq_p.size = 28U;
    assert(nv_rs_modeset_acquire_permissions(&right_gpu_acquirer, &acq_p) == 0);
    assert(acq_buf[4] == 9U && acq_buf[8] == 2U && acq_buf[12] == 0x5a && acq_buf[27] == 0x5a && acq_buf[28] == 0xee);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "perm_latch_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "permission_grant_latches_rm_instance", cwd=tmp)

    def test_cursor_off_invalidates_hw_cursor_cache_and_enforces_ownership(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        commit_fn = extract_function(source, "static int kms_hw_commit_head(")
        find_disp_head_fn = extract_function(
            source, "static struct nv_rs_kms_device_slot *nv_rs_modeset_find_disp_head_locked("
        )
        auth_fn = extract_function(source, "static int nv_rs_modeset_authorize_disp_head_locked(")
        set_cursor_fn = extract_function(source, "static long nv_rs_modeset_set_cursor_image(")
        set_lut_fn = extract_function(source, "static long nv_rs_modeset_set_lut(")
        win_commit_bytes_def = extract_block(source, "#define NVDISP_WIN_COMMIT_BYTES", "\n")
        harness = f"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;

#define __KERNEL__
#define __iomem
#define __user
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_MAX_DEVICES_PER_FILE 8U
#define NV_RS_KMS_CONN_HDMI 2U
#define NV_RS_KMS_CONN_DP   3U
#define NV_RS_KMS_CONN_EDP  4U
{extract_block(source, "#define NV_UDISP_CHANNEL_STRIDE", "#define NVDISP_WIN_SET_SURF_LO_ISO0    0x0670U")}
{extract_block(source, "#define NVDISP_HEAD_SET_CONTEXT_DMA_CRC", "#define NVDISP_HEAD_SET_CRC_CONTROL     0x0184U")}
#ifndef ETIMEDOUT
#define ETIMEDOUT 110
#endif
#define pr_warn(...) ((void)0)
#define pr_warn_ratelimited pr_warn
#define pr_info pr_warn
static int nv_rs_modeset_owner_lock, nv_rs_kms_lock;
static int *tracked_commit_lock = NULL;
static u32 commit_lock_acquires = 0U;
static int *commit_lock_hook_target = NULL;
static u32 *commit_lock_hook_dpy_ptr = NULL;
static u32 commit_lock_hook_dpy_val = 0U;
static bool *commit_lock_hook_removing_ptr = NULL;
static void mutex_lock(int *m) {{
    assert(*m == 0);
    *m = 1;
    if (m == tracked_commit_lock)
        commit_lock_acquires++;
    if (m == commit_lock_hook_target) {{
        if (commit_lock_hook_dpy_ptr) {{
            *commit_lock_hook_dpy_ptr = commit_lock_hook_dpy_val;
            commit_lock_hook_dpy_ptr = NULL;
        }}
        if (commit_lock_hook_removing_ptr) {{
            *commit_lock_hook_removing_ptr = true;
            commit_lock_hook_removing_ptr = NULL;
        }}
        commit_lock_hook_target = NULL;
    }}
}}
static void mutex_unlock(int *m) {{ assert(*m == 1); *m = 0; }}
static inline u32 readl(const void *p) {{ (void)p; return 0U; }}
static int copy_from_user(void *dst, const void *src, size_t n) {{ memcpy(dst, src, n); return 0; }}
static int copy_to_user(void *dst, const void *src, size_t n);

{hdmi_abi()}
#define smp_load_acquire(p) (*(p))
struct nv_rs_kms_ioctl_params {{ u64 address; u32 size; u32 cmd; }};
struct nv_rs_kms_mode_timings {{
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
}};
struct page;
struct nv_rs_kms_memory {{
    u64 handle_id;
    u64 size;
    u8 block_linear, is_vidmem, no_scanout, has_surface_params;
    u32 surface_layout, log2_gobs_per_block_y, pitch_in_blocks;
    u64 vram_offset;
    u32 rm_mem_handle, rm_ctxdma_handle;
    struct page **pages;
}};
#include "nv_rs_surface_valid.h"
struct nv_rs_dp_dsc_plan {{ u32 dsc_enabled; }};
struct nv_rs_modeset_dma_buf {{ void *cpu_va; }};
#define NV_RS_KMS_ELD_MAX_BYTES 96U
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
struct nv_rs_kms_head_state {{
    bool hw_active, hw_win_off, hw_win_off_unconfirmed, hw_detach_pending, hw_disable_cleanup_pending, hw_dsc_enabled, hw_10bpc, crc_notifier_ready, hw_audio_active;
    u32 dpy_id, hw_dpy_id, hw_pending_cleanup_dpy_mask, hw_sor, hw_sor_proto, hw_cursor_w, crc_notifier_ctxdma;
    u32 hw_audio_dpy_id, hw_audio_cleanup_mask, hw_audio_cleanup_dpy_id;
    u32 cursor_surface_handle, lut_seq;
    int vblank_irq_slot;
    bool vblank_irq_armed;
    u8 hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES], hw_audio_eld_len, hw_audio_max_freq;
    u64 hw_cursor_handle_id;
    struct nv_rs_kms_mode_timings hw_mode;
    struct nv_rs_dp_dsc_plan hw_dsc_plan, pending_dsc_plan;
    struct nv_rs_hdmi_output hw_hdmi;
}};
struct nv_rs_kms_device {{
    int commit_lock;
    bool removing;
    bool rm_open; u32 gpu_id;
    bool rm_disp_ready, connector_probe_ok, has_physical_connectors, hw_channels_ready;
    bool dp_manual_enabled;
    u32 ca_boot_dpy, ca_boot_head, ca_boot_sor, num_heads;
    struct {{
        u32 core_channel_class, window_channel_class, cursor_channel_class, max_sors;
        u8 generic_page_kind, page_kind_generation, sector_layout;
        bool is_gsp_rm;
    }} caps;
    void __iomem *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask, dsc_teardown_sleep_mask, dsc_disconnected_mask;
    u32 hdmi_pending_disable_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
}};
struct nv_rs_kms_head_commit {{
    u32 src_x, src_y, src_w, src_h;
    u32 head, enable, dpy_id, connector_type, sor_index, fb_width, fb_height, fb_pitch, fb_format, fb_offset;
    u64 fb_modifier, primary_dma_addr;
    u8 tearing, hdmi_modeset, primary_dma_valid;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem, *cursor_mem;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
    u8 audio_eld[NV_RS_KMS_ELD_MAX_BYTES], audio_eld_len, audio_max_freq;
}};
struct nv_rs_kms_device_slot {{
    bool in_use;
    u32 handle, rm_device_id, num_disps, num_heads;
    struct nv_rs_kms_device *kms_dev;
}};
struct nv_rs_modeset_file {{
    int lock;
    bool is_owner;
    u32 perm_head_mask;
    u32 perm_dpy_mask;
    u8 perm_layer_mask;
    struct nv_rs_kms_device_slot dev;
}};

static u32 cursor_push_calls = 0, core_kickoff_calls = 0;
static u32 nvkms_kickoff_lock_checks = 0, nvkms_cursor_push_lock_checks = 0;
static u32 nvkms_copy_to_user_lock_checks = 0;
static const struct nv_rs_kms_device *active_nvkms_dev = NULL;
static const struct nv_rs_modeset_file *active_nvkms_file = NULL;
static u64 last_cursor_push_handle = 0;
static u32 last_cursor_push_w = 0;

static int copy_to_user(void *dst, const void *src, size_t n) {{
    if (active_nvkms_dev) {{
        assert(nv_rs_modeset_owner_lock == 0);
        assert(nv_rs_kms_lock == 0);
        assert(active_nvkms_dev->commit_lock == 0);
        if (active_nvkms_file)
            assert(active_nvkms_file->lock == 0);
        nvkms_copy_to_user_lock_checks++;
    }}
    memcpy(dst, src, n);
    return 0;
}}

static void assert_nvkms_push_locks_held(const struct nv_rs_kms_device *d) {{
    if (!active_nvkms_dev)
        return;
    if (d)
        assert(d == active_nvkms_dev);
    assert(nv_rs_modeset_owner_lock == 1);
    assert(active_nvkms_dev->commit_lock == 1);
    assert(nv_rs_kms_lock == 0);
    if (active_nvkms_file)
        assert(active_nvkms_file->lock == 1);
}}

static struct nv_rs_kms_device_slot *nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 h) {{
    return (f->dev.in_use && f->dev.handle == h) ? &f->dev : NULL;
}}
static bool kms_dev_removing_locked(const struct nv_rs_kms_device *d) {{
    assert(nv_rs_kms_lock == 1);
    return d->removing;
}}
static bool nv_rs_modeset_is_owner_locked(const struct nv_rs_modeset_file *f,
                                          const struct nv_rs_kms_device_slot *d) {{
    (void)d;
    assert(nv_rs_modeset_owner_lock == 1);
    assert(f->lock == 1);
    return f->is_owner;
}}
static u8 nv_rs_nvkms_perm_has_head(u64 file_id, u32 rm_id, u32 disp_idx, u32 head,
                                    u32 head_dpy_mask, u8 required_layers) {{
    const struct nv_rs_modeset_file *f = (const struct nv_rs_modeset_file *)(uintptr_t)file_id;
    (void)rm_id;
    assert(nv_rs_modeset_owner_lock == 1);
    assert(f->lock == 1);
    if (disp_idx != 0U || head >= NV_RS_KMS_MAX_HEADS)
        return 0U;
    if ((f->perm_head_mask & (1U << head)) == 0U)
        return 0U;
    if (head_dpy_mask == 0U || (f->perm_dpy_mask & head_dpy_mask) == 0U)
        return 0U;
    if (required_layers != 0U && (f->perm_layer_mask & required_layers) != required_layers)
        return 0U;
    return 1U;
}}
static int nv_rs_nvkms_validate_set_cursor_image(u64 a, u32 sz, u32 d, u32 disp, u32 head) {{
    (void)a; (void)sz; (void)d; (void)disp; (void)head; return 0;
}}
static int nv_rs_nvkms_validate_set_lut(u64 a, u32 sz, u32 d, u32 disp, u32 head) {{
    (void)a; (void)sz; (void)d; (void)disp; (void)head; return 0;
}}
static int nv_rs_nvkms_surface_exists(u64 f, u32 d, u32 s) {{ (void)f; (void)d; (void)s; return 1; }}
static int kms_validate_output_bpc_locked(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u32 sor,
                                          const struct nv_rs_kms_mode_timings *m, u32 fmt,
                                          bool *out_10bpc, bool confirmed_only,
                                          struct nv_rs_hdmi_output *hdmi) {{
    (void)confirmed_only; (void)hdmi; (void)d; (void)dpy; (void)ct; (void)sor; (void)m; (void)fmt;
    if (out_10bpc)
        *out_10bpc = false;
    return 0;
}}
static bool nvdisp_win_resolve_src_rect(const struct nv_rs_kms_head_commit *c, u32 *xy, u32 *wh) {{
    (void)c; (void)xy; (void)wh; return false;
}}
/* no test here shows a framebuffer */
static bool kms_scanout_vram_unresolved(const struct nv_rs_kms_memory *mem) {{ assert(!mem); return false; }}
static bool nvdisp_fourcc_is_10bpc(u32 f) {{ (void)f; return false; }}
static u32 nvdisp_fourcc_to_hw_fmt(u32 c, u32 f) {{ (void)c; (void)f; return 0xcfU; }}
static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {{
    (void)c; (void)pb; (void)put; (void)n;
    assert_nvkms_push_locks_held(NULL);
    return true;
}}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{
    (void)pb; (void)m; (void)d;
    assert_nvkms_push_locks_held(NULL);
    *put += 8U;
}}
static void nvdisp_pb_kickoff(void *c, u32 put) {{
    (void)c; (void)put;
    if (active_nvkms_dev) {{
        assert_nvkms_push_locks_held(NULL);
        nvkms_kickoff_lock_checks++;
    }}
    core_kickoff_calls++;
}}
static bool nvdisp_pb_wait_idle(void *c, u32 put) {{ (void)c; (void)put; return true; }}
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 fb) {{ (void)d; (void)dpy; return fb; }}
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u32 frl_rate) {{
    (void)d; (void)dpy; (void)ct; (void)frl_rate; return NVDISP_SOR_PROTO_DP_A;
}}
{KMS_FAIL_NOOP_STUB}
{KMS_HDMI_COMMIT_NOOP_STUBS}
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *d, u32 hbase, const struct nv_rs_dp_dsc_plan *p) {{ (void)d; (void)hbase; (void)p; }}
static void kms_hw_push_cursor_core(struct nv_rs_kms_device *d, u32 hbase, const struct nv_rs_kms_head_commit *c) {{
    (void)hbase;
    if (active_nvkms_dev) {{
        assert_nvkms_push_locks_held(d);
        nvkms_cursor_push_lock_checks++;
    }}
    cursor_push_calls++;
    last_cursor_push_handle = c->cursor_mem ? c->cursor_mem->handle_id : 0ULL;
    last_cursor_push_w = c->cursor_w;
}}
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *d, u32 h, s32 x, s32 y) {{ (void)d; (void)h; (void)x; (void)y; }}
static int mock_rearm_vblank_rc = 0;
static int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head) {{ (void)gpu_id; (void)head; return mock_rearm_vblank_rc; }}
static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre) {{ (void)d; (void)hs; (void)pre; }}
static bool kms_wait_core_idle_gsp(struct nv_rs_kms_device *d) {{ (void)d; return true; }}
static void kms_send_hdmi_packets_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 head) {{ (void)d; (void)dpy; (void)head; }}
static void kms_audio_enable_head(struct nv_rs_kms_device *d, u32 h, struct nv_rs_kms_head_state *hs, const struct nv_rs_kms_head_commit *c) {{ (void)d; (void)h; (void)hs; (void)c; }}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 dpy) {{ (void)d; (void)dpy; return true; }}
static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 sor, u32 head,
                                  u32 proto, const struct nv_rs_kms_mode_timings *m, u64 pclk_hz,
                                  bool is_10bpc, bool prev_dsc, struct nv_rs_dp_dsc_plan *out_plan) {{
    (void)d; (void)dpy; (void)sor; (void)head; (void)proto; (void)m; (void)pclk_hz; (void)is_10bpc; (void)prev_dsc;
    memset(out_plan, 0, sizeof(*out_plan));
    return true;
}}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {{ (void)d; (void)a; (void)b; (void)c; }}
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) {{ (void)d; return 0U; }}
static bool kms_dp_is_disconnected(const struct nv_rs_kms_device *d, u32 dpy) {{ (void)d; (void)dpy; return false; }}
static void kms_dp_clear_disconnected(struct nv_rs_kms_device *d, u32 dpy) {{ (void)d; (void)dpy; }}
{KMS_DP_SLEEP_RESTORE_STUBS}
{extract_function(source, "static void kms_dp_update_head_cleanup(")}
static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 skip) {{
    (void)d; (void)hs; (void)skip; return true;
}}
static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 dpy) {{ (void)d; (void)hs; (void)dpy; }}
{KMS_HW_DETACH_HEAD_CORE_STUB}
{KMS_HW_QUIESCE_HEADS_FOR_ENABLE_STUB}

{extract_function(source, "static void __iomem *kms_hw_window_ctrl(")}
#define BIT(n) (1U << (n))
#define msleep(ms) ((void)(ms))
static bool ca_multi, ca_rgb8;
{win_commit_bytes_def}
{extract_function(source, "static bool kms_hw_window_usable(")}
{extract_function(source, "static void kms_hw_push_window_off(")}
{extract_function(source, "static void kms_hw_kick_window_update(")}
{extract_function(source, "static bool ca_firmware_head(")}
{extract_function(source, "static inline bool nvdisp_core_is_c9_plus(")}
{extract_function(source, "static inline u32 nvdisp_head_base(")}
{extract_function(source, "static bool ca_dp_route_matches(")}
{extract_function(source, "static u32 ca_possible_heads(")}
{extract_function(source, "static int ca_check_route(")}
{extract_function(source, "static bool ca_use_rgb8(")}
{extract_function(source, "static int ca_secondary_tile(")}
{extract_block(source, "struct ca_boot_state {", "};")}
{extract_function(source, "static void ca_independent_core_update(")}
{extract_function(source, "static void ca_restore_boot(")}
{extract_function(source, "static bool kms_rearm_head_vblank_irq(")}
{extract_function(source, "static bool kms_audio_returns(")}
{commit_fn}
{find_disp_head_fn}
{auth_fn}
{set_cursor_fn}
{set_lut_fn}

static void assert_no_locks_held(const struct nv_rs_modeset_file *f,
                                 const struct nv_rs_kms_device *d) {{
    assert(nv_rs_modeset_owner_lock == 0);
    assert(nv_rs_kms_lock == 0);
    assert(f->lock == 0);
    assert(d->commit_lock == 0);
}}

static long call_set_cursor_image(struct nv_rs_modeset_file *f,
                                  const struct nv_rs_kms_device *d,
                                  const struct nv_rs_kms_ioctl_params *p) {{
    active_nvkms_dev = d;
    active_nvkms_file = f;
    long rc = nv_rs_modeset_set_cursor_image(f, p);
    active_nvkms_dev = NULL;
    active_nvkms_file = NULL;
    assert_no_locks_held(f, d);
    return rc;
}}

static long call_set_lut(struct nv_rs_modeset_file *f,
                         const struct nv_rs_kms_device *d,
                         const struct nv_rs_kms_ioctl_params *p) {{
    active_nvkms_dev = d;
    active_nvkms_file = f;
    long rc = nv_rs_modeset_set_lut(f, p);
    active_nvkms_dev = NULL;
    active_nvkms_file = NULL;
    assert_no_locks_held(f, d);
    return rc;
}}

int main(void) {{
    struct nv_rs_kms_device dev;
    struct nv_rs_modeset_file f_owner, f_other, f_perm;
    struct nv_rs_kms_memory cur_mem;
    struct nv_rs_kms_head_commit commit;
    u8 bar0[0x70000];
    u32 pb = 0;

    memset(&dev, 0, sizeof(dev));
    memset(&f_owner, 0, sizeof(f_owner));
    memset(&f_other, 0, sizeof(f_other));
    memset(&f_perm, 0, sizeof(f_perm));
    memset(&cur_mem, 0, sizeof(cur_mem));
    memset(&commit, 0, sizeof(commit));
    memset(bar0, 0, sizeof(bar0));

    dev.rm_disp_ready = true;
    dev.connector_probe_ok = true;
    dev.has_physical_connectors = true;
    dev.hw_channels_ready = true;
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.window_channel_class = 0xc67eU;
    dev.caps.max_sors = 4U;
    dev.num_heads = 2U;
    dev.disp_bar0 = bar0;
    dev.core_pb.cpu_va = &pb;
    dev.cursor_ready[0] = true;

    f_owner.is_owner = true;
    f_owner.dev = (struct nv_rs_kms_device_slot){{ .in_use = true, .handle = 1U, .rm_device_id = 0U, .num_disps = 1U, .num_heads = 2U, .kms_dev = &dev }};
    f_other.is_owner = false;
    f_other.dev = f_owner.dev;
    f_perm.is_owner = false;
    f_perm.perm_head_mask = 1U << 0;
    f_perm.perm_dpy_mask = 1U;
    f_perm.perm_layer_mask = 1U;
    f_perm.dev = f_owner.dev;

    /* 1. Initial DRM commit with a cursor. */
    cur_mem.handle_id = 0x42ULL;
    commit.head = 0U;
    commit.enable = 1U;
    commit.dpy_id = 1U;
    commit.connector_type = NV_RS_KMS_CONN_DP;
    commit.mode = (struct nv_rs_kms_mode_timings){{
        .pixel_clock_khz = 148500U, .hdisplay = 1920U, .hsync_start = 2008U, .hsync_end = 2052U, .htotal = 2200U,
        .vdisplay = 1080U, .vsync_start = 1084U, .vsync_end = 1089U, .vtotal = 1125U,
    }};
    commit.cursor_mem = &cur_mem;
    commit.cursor_w = 64U;
    commit.cursor_h = 64U;
    assert(kms_hw_commit_head(&dev, &commit, NULL, NULL) == 0);
    assert(cursor_push_calls == 1U);
    assert(last_cursor_push_handle == 0x42ULL && last_cursor_push_w == 64U);
    assert(dev.heads[0].hw_cursor_handle_id == 0x42ULL && dev.heads[0].hw_cursor_w == 64U);

    /* 2. Second file without ownership MUST be refused (-EPERM) on cursor-off and SET_LUT,
     * pushing nothing to the Core channel, never waiting on commit_lock, and leaving cached
     * cursor/LUT state untouched. */
    tracked_commit_lock = &dev.commit_lock;
    u8 cur_buf[52];
    memset(cur_buf, 0, sizeof(cur_buf));
    u32 cur_req[4] = {{ 1U, 1U, 0U, 0U }};
    memcpy(cur_buf, cur_req, sizeof(cur_req));
    struct nv_rs_kms_ioctl_params cur_p = {{ .address = (u64)(uintptr_t)cur_buf, .size = sizeof(cur_buf) }};
    u32 put_before = dev.core_put;
    u32 kicks_before = core_kickoff_calls;
    u32 commit_locks_before = commit_lock_acquires;
    assert(call_set_cursor_image(&f_other, &dev, &cur_p) == -EPERM);
    assert(dev.core_put == put_before);
    assert(core_kickoff_calls == kicks_before);
    assert(commit_lock_acquires == commit_locks_before);
    assert(cursor_push_calls == 1U);
    assert(dev.heads[0].hw_cursor_handle_id == 0x42ULL && dev.heads[0].hw_cursor_w == 64U);

    u8 lut_buf[72];
    memset(lut_buf, 0, sizeof(lut_buf));
    u32 lut_req[3] = {{ 1U, 1U, 0U }};
    memcpy(lut_buf, lut_req, sizeof(lut_req));
    struct nv_rs_kms_ioctl_params lut_p = {{ .address = (u64)(uintptr_t)lut_buf, .size = sizeof(lut_buf) }};
    assert(call_set_lut(&f_other, &dev, &lut_p) == -EPERM);
    assert(dev.core_put == put_before);
    assert(core_kickoff_calls == kicks_before);
    assert(commit_lock_acquires == commit_locks_before);
    assert(dev.heads[0].lut_seq == 0U);

    /* 3. Owner turns cursor off via NVKMS SET_CURSOR_IMAGE(surface=0): Core cursor-off runs and
     * cached DRM cursor state (hw_cursor_handle_id, hw_cursor_w) is invalidated. */
    dev.heads[0].cursor_surface_handle = 7U;
    assert(call_set_cursor_image(&f_owner, &dev, &cur_p) == 0);
    assert(cursor_push_calls == 2U);
    assert(last_cursor_push_handle == 0ULL && last_cursor_push_w == 0U);
    assert(dev.heads[0].cursor_surface_handle == 0U);
    assert(dev.heads[0].hw_cursor_handle_id == 0ULL && dev.heads[0].hw_cursor_w == 0U);

    /* 4. Next DRM commit with the exact same cursor buffer & width MUST re-program the cursor. */
    assert(kms_hw_commit_head(&dev, &commit, NULL, NULL) == 0);
    assert(cursor_push_calls == 3U);
    assert(last_cursor_push_handle == 0x42ULL && last_cursor_push_w == 64U);
    assert(dev.heads[0].hw_cursor_handle_id == 0x42ULL && dev.heads[0].hw_cursor_w == 64U);

    /* 5. Owner and a file with head/display-scoped permission can issue disabled SET_LUT
     * on the granted head/display, while ungranted head, ungranted display, and cursor-off fail -EPERM. */
    assert(call_set_lut(&f_owner, &dev, &lut_p) == 0);
    assert(dev.heads[0].lut_seq == 1U);
    assert(call_set_lut(&f_perm, &dev, &lut_p) == 0);
    assert(dev.heads[0].lut_seq == 2U);
    assert(call_set_cursor_image(&f_perm, &dev, &cur_p) == -EPERM);

    u8 lut_head1_buf[72];
    memset(lut_head1_buf, 0, sizeof(lut_head1_buf));
    u32 lut_head1_req[3] = {{ 1U, 1U, 1U }};
    memcpy(lut_head1_buf, lut_head1_req, sizeof(lut_head1_req));
    struct nv_rs_kms_ioctl_params lut_head1_p = {{ .address = (u64)(uintptr_t)lut_head1_buf, .size = sizeof(lut_head1_buf) }};
    commit_locks_before = commit_lock_acquires;
    assert(call_set_lut(&f_perm, &dev, &lut_head1_p) == -EPERM);
    assert(commit_lock_acquires == commit_locks_before);
    assert(dev.heads[1].lut_seq == 0U);

    dev.heads[0].hw_dpy_id = 0U;
    dev.heads[0].dpy_id = 0U;
    assert(call_set_lut(&f_perm, &dev, &lut_p) == -EPERM);
    assert(dev.heads[0].lut_seq == 2U);

    dev.heads[0].hw_dpy_id = 2U;
    assert(call_set_lut(&f_perm, &dev, &lut_p) == -EPERM);
    assert(dev.heads[0].lut_seq == 2U);

    /* 6. Concurrent DRM commit handoff: head 0 starts on ungranted display 2U and transitions
     * to granted display 1U before commit_lock is acquired. SET_LUT must wait for commit_lock
     * and judge the delegated caller against the post-commit binding rather than rejecting early. */
    commit_lock_hook_target = &dev.commit_lock;
    commit_lock_hook_dpy_ptr = &dev.heads[0].hw_dpy_id;
    commit_lock_hook_dpy_val = 1U;
    assert(call_set_lut(&f_perm, &dev, &lut_p) == 0);
    assert(dev.heads[0].lut_seq == 3U);

    /* 7. GPU-removal cutoff:
     * (a) Removal racing between authorization and commit_lock acquisition in SET_CURSOR_IMAGE
     *     must be caught by the post-commit_lock recheck (-ENODEV, no Core push/kickoff).
     * (b) Once dev.removing is already set (before slot revocation), authorized cursor-off and
     *     SET_LUT calls must return -ENODEV without polling/kicking Core. */
    put_before = dev.core_put;
    kicks_before = core_kickoff_calls;
    u32 cursor_pushes_before = cursor_push_calls;
    dev.removing = false;
    commit_lock_hook_target = &dev.commit_lock;
    commit_lock_hook_removing_ptr = &dev.removing;
    assert(call_set_cursor_image(&f_owner, &dev, &cur_p) == -ENODEV);
    assert(dev.removing == true);
    assert(dev.core_put == put_before);
    assert(core_kickoff_calls == kicks_before);
    assert(cursor_push_calls == cursor_pushes_before);
    assert(call_set_cursor_image(&f_owner, &dev, &cur_p) == -ENODEV);
    assert(call_set_lut(&f_owner, &dev, &lut_p) == -ENODEV);
    assert(call_set_lut(&f_perm, &dev, &lut_p) == -ENODEV);
    assert(dev.core_put == put_before);
    assert(core_kickoff_calls == kicks_before);
    assert(cursor_push_calls == cursor_pushes_before);
    assert(dev.heads[0].lut_seq == 3U);
    assert(nvkms_cursor_push_lock_checks == 1U);
    assert(nvkms_kickoff_lock_checks == 4U);
    assert(nvkms_copy_to_user_lock_checks == 4U);
    dev.removing = false;

    /* 8. vblank_irq_armed tracks rearm_vblank_intr: false -> true on 0,
     * and clears true -> false on -EBUSY / -ENODEV. */
    dev.rm_open = true;
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.heads[0].vblank_irq_slot = 0;
    dev.heads[0].vblank_irq_armed = false;
    mock_rearm_vblank_rc = -ENODEV;
    assert(kms_hw_commit_head(&dev, &commit, NULL, NULL) == 0);
    assert(!dev.heads[0].vblank_irq_armed);

    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.heads[0].vblank_irq_slot = 0;
    dev.heads[0].vblank_irq_armed = false;
    mock_rearm_vblank_rc = 0;
    assert(kms_hw_commit_head(&dev, &commit, NULL, NULL) == 0);
    assert(dev.heads[0].vblank_irq_armed);

    commit.mode.pixel_clock_khz += 1000U;
    mock_rearm_vblank_rc = -EBUSY;
    assert(kms_hw_commit_head(&dev, &commit, NULL, NULL) == 0);
    assert(!dev.heads[0].vblank_irq_armed);

    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    dev.heads[0].vblank_irq_slot = 0;
    dev.heads[0].vblank_irq_armed = true;
    mock_rearm_vblank_rc = -ENODEV;
    assert(kms_hw_commit_head(&dev, &commit, NULL, NULL) == 0);
    assert(!dev.heads[0].vblank_irq_armed);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "cursor_off_owner_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", f"-I{MODESET_SOURCE.parent}", "-x", "c", "-", "-o", probe],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "cursor_off_invalidates_hw_cursor_cache", cwd=tmp)


    def test_side_modeset_waits_for_boot_hardware(self):
        source = DRM_SOURCE.read_text()
        helper = (extract_function(source, 'static bool nv_rs_drm_boot_route(') + '\n' +
                  extract_function(source, 'static int nv_rs_wait_boot_commit('))
        harness = r'''
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <errno.h>
typedef unsigned u32;
#define BIT(i) (1U << (i))
#define HZ 100
struct completion { bool done; };
struct commit { struct completion hw_done; };
struct drm_crtc_state { bool active, modeset; struct commit *commit; };
struct crtc { int mutex; struct drm_crtc_state *state; };
struct nv_rs_drm_device { void *kms_dev; unsigned num_heads; struct { struct crtc base; } crtcs[2]; };
typedef struct { struct drm_crtc_state *states[2]; void *acquire_ctx; } nv_rs_drm_atomic_state_t;
static struct nv_rs_drm_device dev;
static int waits, locks, lock_error;
static long wait_result = 1;
static void nv_rs_kms_boot_route(void *d, u32 *b, u32 *p, u32 *s) { (void)d; *b=0; *p=1; *s=2; }
struct nv_rs_kms_device;
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *d, int *idx) { *idx = 0; return d->kms_dev; }
static void nv_rs_kms_exit(int idx) { (void)idx; }
static struct drm_crtc_state *drm_atomic_get_new_crtc_state(nv_rs_drm_atomic_state_t *s, struct crtc *c) { return s->states[c == &dev.crtcs[1].base]; }
static bool drm_atomic_crtc_needs_modeset(struct drm_crtc_state *s) { return s->modeset; }
static int drm_modeset_lock(int *m, void *ctx) { (void)m; (void)ctx; locks++; return lock_error; }
static bool completion_done(struct completion *c) { return c->done; }
static long wait_for_completion_interruptible_timeout(struct completion *c, long t) { (void)c; (void)t; waits++; return wait_result; }
#define NV_RS_WAIT_TIMEOUT(module, expired, budget_ms, ...) ({ (void)(budget_ms); (expired); })
'''
        main = r'''
int main(void) {
 struct commit commit = {0};
 struct drm_crtc_state boot = {true, true, &commit}, side = {true, true, 0};
 nv_rs_drm_atomic_state_t state = {{0, &side}, 0};
 dev.kms_dev=&dev; dev.num_heads=2; dev.crtcs[0].base.state=&boot;
 assert(nv_rs_wait_boot_commit(&dev,&state,true)==-EBUSY);
 assert(waits==0 && locks==1 && state.states[0]==0);
 commit.hw_done.done=true;
 assert(nv_rs_wait_boot_commit(&dev,&state,true)==0);
 assert(nv_rs_wait_boot_commit(&dev,&state,false)==0 && waits==1);
 wait_result=0;
 assert(nv_rs_wait_boot_commit(&dev,&state,false)==-ETIMEDOUT);
 wait_result=-EINTR;
 assert(nv_rs_wait_boot_commit(&dev,&state,false)==-EINTR);
 lock_error=-EDEADLK;
 assert(nv_rs_wait_boot_commit(&dev,&state,false)==-EDEADLK);
 state.states[0]=&boot;
 assert(nv_rs_wait_boot_commit(&dev,&state,true)==0);
 state.states[0]=0; side.modeset=false;
 assert(nv_rs_wait_boot_commit(&dev,&state,true)==0);
 return 0;
}
'''
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / 'probe'
            subprocess.run([*cc_cmd(), '-std=c11', '-Wall', '-Werror', '-x', 'c', '-', '-o', str(exe)], input=harness+helper+main, text=True, check=True)
            self._run_probe(exe, "side_modeset_waits_for_boot_hardware", cwd=tmp)

    def test_kms_enable_vblank_updates_vblank_irq_armed(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        rearm_fn = extract_function(source, "static bool kms_rearm_head_vblank_irq(")
        enable_fn = extract_function(source, "static int kms_enable_vblank(")
        harness = f"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint32_t u32;
#define NV_RS_KMS_MAX_HEADS 4U
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))

typedef struct {{ int v; }} atomic_t;
static inline void atomic_set(atomic_t *a, int v) {{ a->v = v; }}
static inline int atomic_xchg(atomic_t *a, int v) {{ int old = a->v; a->v = v; return old; }}

static int wq_dummy;
static void *nv_rs_kms_wq = &wq_dummy;
#define spin_lock_irqsave(l, f) do {{ (f) = 0UL; assert(!*(l)); *(l) = 1; }} while (0)
#define spin_unlock_irqrestore(l, f) do {{ (void)(f); assert(*(l)); *(l) = 0; }} while (0)

struct nv_rs_kms_head_state {{
    int vblank_work_lock;
    atomic_t hw_vblank_seen;
    atomic_t vblank_enabled;
    int vblank_irq_slot;
    bool vblank_irq_armed;
    u32 vblank_start_calls;
}};

struct nv_rs_kms_device {{
    u32 num_heads;
    u32 gpu_id;
    bool rm_open;
    struct nv_rs_kms_head_state heads[4];
}};

static void kms_start_vblank_locked(struct nv_rs_kms_head_state *hs) {{
    assert(hs->vblank_work_lock == 1);
    hs->vblank_start_calls++;
}}

static int mock_rearm_rc = 0;
static u32 mock_rearm_calls = 0;
static u32 mock_rearm_gpu = 0;
static u32 mock_rearm_head = 0;
static int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head) {{
    mock_rearm_calls++;
    mock_rearm_gpu = gpu_id;
    mock_rearm_head = head;
    return mock_rearm_rc;
}}

{rearm_fn}

{enable_fn}

int main(void) {{
    struct nv_rs_kms_device dev;
    memset(&dev, 0, sizeof(dev));
    dev.num_heads = 2U;
    dev.gpu_id = 7U;
    dev.rm_open = true;
    dev.heads[0].vblank_irq_slot = 0;
    dev.heads[0].vblank_irq_armed = false;

    assert(kms_enable_vblank(NULL, 0U) == -EINVAL);
    assert(kms_enable_vblank(&dev, 2U) == -EINVAL);

    /* Unregistered slot or closed RM skips rearm and preserves vblank_irq_armed. */
    dev.heads[1].vblank_irq_slot = -1;
    dev.heads[1].vblank_irq_armed = false;
    assert(kms_enable_vblank(&dev, 1U) == 0);
    assert(mock_rearm_calls == 0U && !dev.heads[1].vblank_irq_armed);

    dev.rm_open = false;
    assert(kms_enable_vblank(&dev, 0U) == 0);
    assert(mock_rearm_calls == 0U && !dev.heads[0].vblank_irq_armed);
    dev.rm_open = true;

    /* Successful rearm (0) transitions false -> true. */
    mock_rearm_rc = 0;
    assert(kms_enable_vblank(&dev, 0U) == 0);
    assert(mock_rearm_calls == 1U && mock_rearm_gpu == 7U && mock_rearm_head == 0U);
    assert(dev.heads[0].vblank_irq_armed);

    /* Subsequent rearm failure (-EBUSY) clears true -> false. */
    mock_rearm_rc = -EBUSY;
    assert(kms_enable_vblank(&dev, 0U) == 0);
    assert(mock_rearm_calls == 2U && !dev.heads[0].vblank_irq_armed);

    /* Re-arm back to true, then verify -ENODEV also clears true -> false. */
    mock_rearm_rc = 0;
    assert(kms_enable_vblank(&dev, 0U) == 0);
    assert(dev.heads[0].vblank_irq_armed);
    mock_rearm_rc = -ENODEV;
    assert(kms_enable_vblank(&dev, 0U) == 0);
    assert(mock_rearm_calls == 4U && !dev.heads[0].vblank_irq_armed);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "enable_vblank_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-D__KERNEL__", "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "kms_enable_vblank_updates_vblank_irq_armed", cwd=tmp)

    def test_dp_log_caps_deduplicates_per_device_and_display(self) -> None:
        source = MODESET_SOURCE.read_text()
        funcs = "\n\n".join(
            [
                extract_function(source, "static int kms_dp_sink_index("),
                extract_function(source, "static void kms_dp_log_caps("),
                extract_function(source, "static bool kms_dp_sink_store_checked("),
            ]
        )
        harness = f"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

struct mutex {{ bool held; }};
static void mutex_lock(struct mutex *m) {{ assert(!m->held); m->held = true; }}
static void mutex_unlock(struct mutex *m) {{ assert(m->held); m->held = false; }}
#define atomic_read(p) (*(p))
static struct mutex nv_rs_dp_sink_lock;

#include "dp_sink_caps.h"

struct nv_rs_kms_device {{
    u32 dp_link_down_mask;
    int dp_unplug_seq[32];
    struct nv_rs_kms_dp_sink dp_sink[32];
    struct nv_rs_kms_dp_caps_log dp_caps_log[32];
    u32 dp_sink_gen[32];
    struct mutex conn_probe_lock;
}};

static u32 mock_pr_info_calls = 0U;
static void pr_info(const char *fmt, ...) {{
    (void)fmt;
    mock_pr_info_calls++;
}}

{funcs}

int main(void) {{
    struct nv_rs_kms_device dev0, dev1;
    struct nv_rs_kms_dp_sink disc;
    int idx200;
    u32 i;

    memset(&dev0, 0, sizeof(dev0));
    memset(&dev1, 0, sizeof(dev1));
    memset(&disc, 0, sizeof(disc));
    idx200 = kms_dp_sink_index(0x200U);
    assert(idx200 >= 0);

    /* Alternating 3 monitors repeatedly must log once per monitor, not on every poll. */
    for (i = 0U; i < 10U; i++) {{
        kms_dp_log_caps(&dev0, 0x200U, 0x83U, true, 0U, 0U, false, 0x1eU, 0xc4U, true, 0x1eU, 4U, true);
        kms_dp_log_caps(&dev0, 0x800U, 0x83U, true, 0U, 0U, false, 0x1eU, 0xc4U, true, 0x1eU, 4U, true);
        kms_dp_log_caps(&dev0, 0x2000U, 0x00U, false, 0x0aU, 0x84U, true, 0U, 0U, false, 0x0aU, 4U, true);
    }}
    assert(mock_pr_info_calls == 3U);

    /* Independent GPU with the same displayId logs independently. */
    kms_dp_log_caps(&dev1, 0x200U, 0x83U, true, 0U, 0U, false, 0x1eU, 0xc4U, true, 0x1eU, 4U, true);
    assert(mock_pr_info_calls == 4U);
    kms_dp_log_caps(&dev1, 0x200U, 0x83U, true, 0U, 0U, false, 0x1eU, 0xc4U, true, 0x1eU, 4U, true);
    assert(mock_pr_info_calls == 4U);

    /* Changing lanes, bw, or live state logs immediately without hash collision. */
    kms_dp_log_caps(&dev0, 0x200U, 0x83U, true, 0U, 0U, false, 0x1eU, 0xc4U, true, 0x1eU, 2U, true);
    assert(mock_pr_info_calls == 5U);
    kms_dp_log_caps(&dev0, 0x200U, 0x83U, true, 0U, 0U, false, 0x1eU, 0xc4U, true, 0x1eU, 2U, false);
    assert(mock_pr_info_calls == 6U);

    /* Stale disconnect (gen != dp_sink_gen[idx]) must NOT clear dp_caps_log. */
    dev0.dp_sink_gen[idx200] = 2U;
    assert(kms_dp_sink_store_checked(&dev0, 0x200U, &disc, 1U, false, 0U));
    assert(dev0.dp_caps_log[idx200].valid == 1U);
    kms_dp_log_caps(&dev0, 0x200U, 0x83U, true, 0U, 0U, false, 0x1eU, 0xc4U, true, 0x1eU, 2U, false);
    assert(mock_pr_info_calls == 6U);

    /* Current disconnect (gen == dp_sink_gen[idx]) clears valid so replug logs again. */
    assert(kms_dp_sink_store_checked(&dev0, 0x200U, &disc, 2U, false, 0U));
    assert(dev0.dp_caps_log[idx200].valid == 0U);
    kms_dp_log_caps(&dev0, 0x200U, 0x83U, true, 0U, 0U, false, 0x1eU, 0xc4U, true, 0x1eU, 2U, false);
    assert(mock_pr_info_calls == 7U);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "dp_log_caps_probe"
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c",
                 f"-I{ROOT / 'kernel-open/nvidia-modeset'}", "-", "-o", str(probe)],
                input=harness,
                text=True,
                check=True,
            )
            self._run_probe(probe, "dp_log_caps_deduplicates_per_device_and_display", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
