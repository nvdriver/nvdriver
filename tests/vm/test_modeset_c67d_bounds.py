"""Record C57D/C67D/C77D core usage and cursor method payloads without a display device."""

import ctypes
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"

MOCK = r"""
#include <assert.h>
#include <stdint.h>
#include <stdbool.h>
typedef uint32_t u32;
typedef uint64_t u64;
struct nv_rs_kms_device { struct { u32 core_channel_class; } caps; u32 core_pb, core_put; };
struct memory { bool is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle; };
struct nv_rs_kms_head_commit { struct memory *cursor_mem; u32 cursor_w; };
static u32 payload[0x3000 / 4];
static bool written[0x3000 / 4];
static void nvdisp_pb_push1(u32 *pb, u32 *put, u32 method, u32 word) {
    (void)pb; (void)put;
    assert((method & 3U) == 0U && (method / 4U) < (sizeof(payload) / sizeof(payload[0])));
    payload[method / 4] = word;
    written[method / 4] = true;
}
"""


def function(source, prefix):
    start = source.index(prefix)
    return source[start:source.index("\n}", start) + 2]


class CoreBoundsTests(unittest.TestCase):
    def test_recorded_method_payloads(self):
        source = SOURCE.read_text()
        defines = "\n".join(line for line in source.splitlines() if line.startswith("#define NVDISP_"))
        cursor = function(source, "static void kms_hw_push_cursor_core(")
        wrapper = r"""
#include <string.h>
u32 run_cursor(unsigned int core, unsigned int cursor_width, unsigned int *out_written) {
    struct nv_rs_kms_device device = {{core}, 0, 0}, *dev = &device;
    struct memory mem = {true, 0x10000, 0x1234};
    struct nv_rs_kms_head_commit commit = {cursor_width ? &mem : 0, cursor_width};
    u32 hbase = 0x2000;
    u32 method = hbase + NVDISP_HEAD_SET_CTRL_CURSOR;
    memset(payload, 0, sizeof(payload));
    memset(written, 0, sizeof(written));
    kms_hw_push_cursor_core(dev, hbase, &commit);
    if (out_written)
        *out_written = written[method / 4] ? 1U : 0U;
    return payload[method / 4];
}
"""
        c9_plus = function(source, "static inline bool nvdisp_core_is_c9_plus(")
        disabled = "static u32 nvdisp_cursor_ctrl_disabled("
        program = "\n".join((MOCK, defines, c9_plus, function(source, "static u32 nvdisp_cursor_size_code("),
                             function(source, disabled) if disabled in source else "", cursor, wrapper))
        with tempfile.TemporaryDirectory() as tmp:
            lib = Path(tmp) / "record.so"
            subprocess.run(["cc", "-shared", "-fPIC", "-Wall", "-Werror", "-x", "c",
                            "-", "-o", lib], input=program, text=True, check=True)
            cdll = ctypes.CDLL(str(lib))
            run_cursor = cdll.run_cursor
            run_cursor.argtypes = [ctypes.c_uint32, ctypes.c_uint32, ctypes.POINTER(ctypes.c_uint32)]
            run_cursor.restype = ctypes.c_uint32
            for core, expected_disabled in [(0xc37d, 0), (0xc57d, 0xcf), (0xc67d, 0xcf), (0xc77d, 0xcf)]:
                was_written = ctypes.c_uint32(0)
                val = run_cursor(core, 0, ctypes.byref(was_written))
                with self.subTest(core=hex(core), cursor="disabled"):
                    self.assertEqual(was_written.value, 1, "NVDISP_HEAD_SET_CTRL_CURSOR must be written")
                    self.assertEqual(val, expected_disabled)
            for core in (0xc57d, 0xc67d, 0xc77d):
                for size, index in [(32, 0), (64, 1), (128, 2), (256, 3)]:
                    was_written = ctypes.c_uint32(0)
                    val = run_cursor(core, size, ctypes.byref(was_written))
                    with self.subTest(core=hex(core), size=size):
                        self.assertEqual(was_written.value, 1, "NVDISP_HEAD_SET_CTRL_CURSOR must be written")
                        self.assertEqual(val, 0x800000cf | (index << 8))

    def test_full_commit_hblank_delay_writes(self):
        """Compile the full kms_hw_commit_head() and verify bounds, storage, and per-head HBLANK_DELAY writes."""
        source = SOURCE.read_text()
        defines = "\n".join(
            line for line in source.splitlines()
            if line.startswith("#define NVDISP_")
        )
        c9_plus_fn = function(source, "static inline bool nvdisp_core_is_c9_plus(")
        ca_indep_fn = function(source, "static void ca_independent_core_update(")
        ca_route_match_fn = function(source, "static bool ca_dp_route_matches(")
        ca_possible_fn = function(source, "static u32 ca_possible_heads(")
        ca_check_fn = function(source, "static int ca_check_route(")
        ca_rgb8_fn = function(source, "static bool ca_use_rgb8(")
        ca_sec_tile_fn = function(source, "static int ca_secondary_tile(")
        ca_boot_idx = source.index("struct ca_boot_state {")
        ca_boot_struct = source[ca_boot_idx:source.index("};", ca_boot_idx) + 2]
        ca_restore_win_fn = function(source, "static void ca_restore_boot_window_only(")
        ca_restore_fn = function(source, "static void ca_restore_boot(")
        iso0_fn = function(source, "static void kms_hw_push_window_iso0(")
        kick_fn = function(source, "static void kms_hw_kick_window_update(")
        hw_vblank_fn = function(source, "static u64 kms_head_hw_vblank_seq(")
        src_rect_fn = function(source, "static int nvdisp_win_resolve_src_rect(")
        commit_fn = function(source, "static int kms_hw_commit_head(")

        harness = f"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
#define __iomem
#define pr_warn(...) ((void)0)
#define pr_warn_ratelimited pr_warn
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_CONN_HDMI 2U
#define NV_RS_KMS_CONN_DP 3U
#define NV_RS_KMS_CONN_EDP 4U
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
#define BIT(n) (1U << (n))
#define msleep(ms) ((void)(ms))
static bool ca_multi, ca_rgb8;
{defines}
typedef struct {{ int64_t counter; }} atomic64_t;
static inline int64_t atomic64_read(const atomic64_t *v) {{ return v->counter; }}
static inline u64 div_u64(u64 n, u32 d) {{ return n / d; }}
static inline u32 readl(const void *p) {{ (void)p; return 0U; }}
static inline u64 nv_rs_modeset_hw_vblank_seq(u32 gpu_id, u32 head) {{ (void)gpu_id; (void)head; return 0ULL; }}

struct nv_rs_kms_mode_timings {{
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
}};
struct nv_rs_kms_memory {{ u64 handle_id; u8 block_linear, is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle; }};
struct nv_rs_dp_dsc_plan {{ u32 dsc_enabled; }};
struct nv_rs_dp_link_prep {{ u32 dummy; }};
struct nv_rs_modeset_dma_buf {{ void *cpu_va; }};
#define NV_RS_KMS_ELD_MAX_BYTES 96U
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
{ca_boot_struct}
struct nv_rs_kms_head_state {{
    bool hw_active, hw_detach_pending, hw_scanout_armed, hw_win_blanked, hw_win_blank_submitted, hw_sor_claimed, hw_disable_cleanup_pending, hw_dsc_enabled, crc_notifier_ready, hw_audio_active;
    u32 hw_dpy_id, hw_pending_cleanup_dpy_mask, hw_sor, hw_sor_proto, hw_cursor_w, hw_fb_format, crc_notifier_ctxdma;
    u32 hw_audio_dpy_id, hw_audio_cleanup_mask, hw_audio_cleanup_dpy_id;
    u32 hw_win_iso0_hi, hw_win_iso0_lo;
    u8 hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES], hw_audio_eld_len, hw_audio_max_freq;
    int vblank_irq_slot;
    u64 hw_cursor_handle_id;
    atomic64_t hw_vblank_seq;
    struct nv_rs_kms_mode_timings hw_mode;
    struct nv_rs_dp_dsc_plan hw_dsc_plan, pending_dsc_plan;
    struct nv_rs_dp_link_prep pending_dp_prep;
    struct ca_boot_state ca_boot_saved;
    bool ca_boot_saved_valid;
}};
struct nv_rs_kms_device {{
    u32 gpu_id;
    bool rm_open, rm_disp_ready, connector_probe_ok, has_physical_connectors, hw_channels_ready;
    bool dp_manual_enabled;
    u32 ca_boot_dpy, ca_boot_head, ca_boot_sor, num_heads;
    struct {{ u32 core_channel_class, window_channel_class, cursor_channel_class, max_sors; }} caps;
    void __iomem *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask, dsc_disconnected_mask, dsc_pending_power_off_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
}};
struct nv_rs_kms_head_commit {{
    u32 head, enable, dpy_id, connector_type, sor_index, fb_width, fb_height, fb_pitch, fb_format, fb_offset;
    u32 src_x, src_y, src_w, src_h;
    u64 fb_modifier, primary_dma_addr, hw_vblank_seq;
    u64 primary_submit_seq, cursor_submit_seq;
    u8 tearing, primary_submitted, cursor_submitted, virtual_scanout;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem, *cursor_mem;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
    u8 audio_eld[NV_RS_KMS_ELD_MAX_BYTES], audio_eld_len, audio_max_freq;
}};

static u32 hblank_delay_writes[NV_RS_KMS_MAX_HEADS];
static u32 hblank_delay_payload[NV_RS_KMS_MAX_HEADS];
static u32 hblank_delay_put[NV_RS_KMS_MAX_HEADS];
static u32 hblank_delay_other_writes = 0U;
static u32 core_update_writes = 0U;
static u32 core_update_payload = 0xffffffffU;
static u32 core_update_put = 0U;
static u32 core_kicked_put = 0U;
static u32 kickoff_seq = 0U;
static u32 core_kickoff_seq = 0U;
static u32 core_update_first_kickoff_seq = 0U;
static u32 core_payload[0x5000 / 4];
static bool core_written[0x5000 / 4];
static u32 core_written_put[0x5000 / 4];
static u32 win_storage_writes = 0U;
static u32 win_storage_payload = 0xffffffffU;
static u32 win_storage_put = 0U;
static u32 win_update_writes = 0U;
static u32 win_update_payload = 0xffffffffU;
static u32 win_update_put = 0U;
static u32 win_kicked_put[NV_RS_KMS_MAX_HEADS];
static u32 win_kickoff_seq[NV_RS_KMS_MAX_HEADS];
static u32 win_update_first_kickoff_seq[NV_RS_KMS_MAX_HEADS];
static u32 active_head_stride = 0x400U;
static u32 core_pb_tag = 0U;
static u32 win_pb_tag = 1U;
static u8 mock_bar0[0x70000];

static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {{
    (void)c; (void)pb; (void)put; (void)n; return true;
}}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{
    assert((m & 3U) == 0U);
    *put += 8U;
    if (pb->cpu_va == &core_pb_tag) {{
        if ((m / 4U) < (sizeof(core_payload) / sizeof(core_payload[0]))) {{
            core_payload[m / 4U] = d;
            core_written[m / 4U] = true;
            core_written_put[m / 4U] = *put;
        }}
        if (m >= NVDISP_CORE_HEAD_BASE) {{
            u32 rel = m - NVDISP_CORE_HEAD_BASE;
            u32 h = rel / active_head_stride;
            u32 off = rel % active_head_stride;
            if (off == NVDISP_HEAD_SET_HBLANK_DELAY) {{
                if (h < NV_RS_KMS_MAX_HEADS) {{
                    hblank_delay_writes[h]++;
                    hblank_delay_payload[h] = d;
                    hblank_delay_put[h] = *put;
                }} else {{
                    hblank_delay_other_writes++;
                }}
            }}
        }}
        if (m == NVDISP_CORE_UPDATE) {{
            core_update_writes++;
            core_update_payload = d;
            core_update_put = *put;
        }}
    }} else if (pb->cpu_va == &win_pb_tag) {{
        if (m == NVDISP_WIN_SET_STORAGE) {{
            win_storage_writes++;
            win_storage_payload = d;
            win_storage_put = *put;
        }} else if (m == NVDISP_WIN_UPDATE) {{
            win_update_writes++;
            win_update_payload = d;
            win_update_put = *put;
        }}
    }}
}}
static void nvdisp_pb_kickoff(void *c, u32 put) {{
    uintptr_t off = (uintptr_t)c - (uintptr_t)mock_bar0;
    kickoff_seq++;
    if (off == 0U) {{
        core_kicked_put = put;
        core_kickoff_seq = kickoff_seq;
        if (core_update_put > 0U && put >= core_update_put && core_update_first_kickoff_seq == 0U)
            core_update_first_kickoff_seq = kickoff_seq;
    }} else if (off >= 0x10000U) {{
        u32 idx = (u32)((off - 0x10000U) / NV_UDISP_CHANNEL_STRIDE);
        assert(((off - 0x10000U) % NV_UDISP_CHANNEL_STRIDE) == 0U && idx < NV_RS_KMS_MAX_HEADS);
        win_kicked_put[idx] = put;
        win_kickoff_seq[idx] = kickoff_seq;
        if (win_update_put > 0U && put >= win_update_put && win_update_first_kickoff_seq[idx] == 0U)
            win_update_first_kickoff_seq[idx] = kickoff_seq;
    }}
}}
static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre_modeset) {{
    (void)d; (void)hs; (void)pre_modeset;
}}
static void kms_audio_enable_head(struct nv_rs_kms_device *d, u32 head, struct nv_rs_kms_head_state *hs,
                                  const struct nv_rs_kms_head_commit *c) {{
    (void)d; (void)head; (void)hs; (void)c;
}}
static int kms_validate_mode_locked(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u32 sor,
                                    const struct nv_rs_kms_mode_timings *m, u32 fmt) {{
    (void)d; (void)dpy; (void)ct; (void)sor; (void)m; (void)fmt; return 0;
}}
static bool nvdisp_fourcc_is_10bpc(u32 f) {{ (void)f; return false; }}
static u32 nvdisp_fourcc_to_hw_fmt(u32 c, u32 f) {{ (void)c; (void)f; return 0xcfU; }}
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 fb, bool *confirmed) {{
    (void)d; (void)dpy; if (confirmed) *confirmed = true; return fb;
}}
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u64 hz) {{
    (void)d; (void)dpy; (void)ct; (void)hz; return 1U;
}}
static bool kms_dp_prepare_link_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 sor,
                                    const struct nv_rs_kms_mode_timings *m, u64 hz, bool b10,
                                    struct nv_rs_dp_link_prep *p, struct nv_rs_dp_dsc_plan *plan) {{
    (void)d; (void)dpy; (void)sor; (void)m; (void)hz; (void)b10; (void)p; (void)plan; return true;
}}
static bool kms_train_dp_link_prepared_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 sor, u32 head,
                                           u32 proto, const struct nv_rs_kms_mode_timings *m, u64 hz,
                                           bool b10, bool prev_dsc, const struct nv_rs_dp_link_prep *p,
                                           struct nv_rs_dp_dsc_plan *plan) {{
    (void)d; (void)dpy; (void)sor; (void)head; (void)proto; (void)m; (void)hz; (void)b10; (void)prev_dsc; (void)p; (void)plan; return true;
}}
static void kms_enable_hdmi_gsp(struct nv_rs_kms_device *d, u32 dpy, bool on) {{ (void)d; (void)dpy; (void)on; }}
static bool kms_train_hdmi_frl_gsp(struct nv_rs_kms_device *d, u32 dpy, u64 hz) {{ (void)d; (void)dpy; (void)hz; return true; }}
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *d, u32 hbase, const struct nv_rs_dp_dsc_plan *p) {{ (void)d; (void)hbase; (void)p; }}
static void kms_hw_push_cursor_core(struct nv_rs_kms_device *d, u32 hbase, const struct nv_rs_kms_head_commit *c) {{ (void)d; (void)hbase; (void)c; }}
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *d, u32 head, s32 x, s32 y) {{ (void)d; (void)head; (void)x; (void)y; }}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 dpy, bool on) {{ (void)d; (void)dpy; (void)on; return 0; }}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {{ (void)d; (void)a; (void)b; (void)c; }}
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) {{ (void)d; return 0U; }}
static bool kms_dp_is_disconnected(const struct nv_rs_kms_device *d, u32 dpy) {{ (void)d; (void)dpy; return false; }}
static void kms_dp_clear_disconnected(struct nv_rs_kms_device *d, u32 dpy) {{ (void)d; (void)dpy; }}
static bool kms_dp_has_pending_power_off(const struct nv_rs_kms_device *d, u32 dpy) {{ (void)d; (void)dpy; return false; }}
static void kms_dp_set_pending_power_off(struct nv_rs_kms_device *d, u32 dpy, bool force) {{ (void)d; (void)dpy; (void)force; }}
static void kms_dp_clear_pending_power_off(struct nv_rs_kms_device *d, u32 dpy) {{ (void)d; (void)dpy; }}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 dpy) {{ (void)d; (void)dpy; return true; }}
static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 skip) {{ (void)d; (void)hs; (void)skip; return true; }}
static bool kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 head) {{ (void)d; (void)head; return true; }}
static bool kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *d, u32 head, u32 dpy) {{ (void)d; (void)head; (void)dpy; return true; }}
static bool kms_hw_quiesce_sor_heads(struct nv_rs_kms_device *d, u32 head, u32 sor) {{ (void)d; (void)head; (void)sor; return true; }}
static bool kms_sor_has_other_claimant(const struct nv_rs_kms_device *d, u32 head, u32 sor, bool inc) {{ (void)d; (void)head; (void)sor; (void)inc; return false; }}
static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 dpy) {{ (void)d; (void)hs; (void)dpy; }}

static bool nvdisp_pb_wait_idle(void *c, u32 put) {{ (void)c; (void)put; return true; }}

{c9_plus_fn}
{ca_indep_fn}
{ca_route_match_fn}
{ca_possible_fn}
{ca_check_fn}
{ca_rgb8_fn}
{ca_sec_tile_fn}
{iso0_fn}
{kick_fn}
{ca_restore_win_fn}
{ca_restore_fn}
{hw_vblank_fn}
{src_rect_fn}
{commit_fn}

static void run_full_commit_check(u32 core_class, u32 win_class, u32 head, u32 width,
                                  bool expect_hblank, u32 expect_storage) {{
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_head_commit c;
    struct nv_rs_kms_memory fb = {{ .handle_id = 1ULL, .is_vidmem = 1U, .vram_offset = 0x10000ULL, .rm_ctxdma_handle = 0xfeed0001U }};
    u32 hbase;
    u32 fmt_m, usage_m, head_usage_m;
    bool is_c57d_plus = (core_class >= 0xc57dU);

    memset(&dev, 0, sizeof(dev));
    memset(&c, 0, sizeof(c));
    dev.has_physical_connectors = true;
    dev.hw_channels_ready = true;
    dev.caps.core_channel_class = core_class;
    dev.caps.window_channel_class = win_class;
    dev.caps.max_sors = 4U;
    dev.disp_bar0 = (void __iomem *)mock_bar0;
    dev.core_pb.cpu_va = &core_pb_tag;
    dev.win_pb[head].cpu_va = &win_pb_tag;
    dev.win_ready[head] = true;
    /* Distinct per-head vblank sequences so head-1 commits prove they sample head 1 (not head 0). */
    for (u32 h = 0U; h < NV_RS_KMS_MAX_HEADS; h++)
        dev.heads[h].hw_vblank_seq.counter = (s64)(100U + h * 37U);

    c.head = head; c.enable = 1U; c.dpy_id = 0x1000U << head; c.connector_type = NV_RS_KMS_CONN_HDMI;
    c.sor_index = head; c.fb_format = 8U;
    c.mode.pixel_clock_khz = 148500U;
    c.mode.hdisplay = width; c.mode.hsync_start = width + 88U; c.mode.hsync_end = width + 132U; c.mode.htotal = width + 280U;
    c.mode.vdisplay = 1080U; c.mode.vsync_start = 1084U; c.mode.vsync_end = 1089U; c.mode.vtotal = 1125U;
    c.primary_mem = &fb; c.fb_width = width; c.fb_height = 1080U; c.fb_pitch = width * 4U;

    active_head_stride = nvdisp_core_is_c9_plus(&dev) ? 0x800U : 0x400U;
    hbase = NVDISP_CORE_HEAD_BASE + head * active_head_stride;
    memset(hblank_delay_writes, 0, sizeof(hblank_delay_writes));
    memset(hblank_delay_payload, 0xff, sizeof(hblank_delay_payload));
    memset(hblank_delay_put, 0, sizeof(hblank_delay_put));
    hblank_delay_other_writes = 0U;
    core_update_writes = 0U;
    core_update_payload = 0xffffffffU;
    core_update_put = 0U;
    core_kicked_put = 0U;
    kickoff_seq = 0U;
    core_kickoff_seq = 0U;
    core_update_first_kickoff_seq = 0U;
    memset(core_payload, 0, sizeof(core_payload));
    memset(core_written, 0, sizeof(core_written));
    memset(core_written_put, 0, sizeof(core_written_put));
    win_storage_writes = 0U;
    win_storage_payload = 0xffffffffU;
    win_storage_put = 0U;
    win_update_writes = 0U;
    win_update_payload = 0xffffffffU;
    win_update_put = 0U;
    memset(win_kicked_put, 0, sizeof(win_kicked_put));
    memset(win_kickoff_seq, 0, sizeof(win_kickoff_seq));
    memset(win_update_first_kickoff_seq, 0, sizeof(win_update_first_kickoff_seq));

    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(c.primary_submitted == 1U && c.hw_vblank_seq == (u64)(100U + head * 37U));
    assert(core_update_writes == 1U && core_update_payload == 0x1U &&
           core_update_put > 0U && core_update_put <= core_kicked_put);

    /* Verify all three bounds methods actually emitted before CORE_UPDATE and within Core kickoff PUT. */
    fmt_m = NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_FMT_BOUNDS_OFF + head * 0x80U;
    usage_m = NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_USAGE_BOUNDS_OFF + head * 0x80U;
    head_usage_m = hbase + NVDISP_HEAD_SET_USAGE_BOUNDS;
    assert(core_written[fmt_m / 4U] && core_written_put[fmt_m / 4U] < core_update_put);
    assert(core_written[usage_m / 4U] && core_written_put[usage_m / 4U] < core_update_put);
    assert(core_written[head_usage_m / 4U] && core_written_put[head_usage_m / 4U] < core_update_put);
    assert(core_payload[fmt_m / 4U] == (is_c57d_plus ? 0x0eU : 0x3ffffU));
    assert(core_payload[usage_m / 4U] == (is_c57d_plus ? (0x10110000U | (width + 22U)) : 0x120000U));
    assert(core_payload[head_usage_m / 4U] == (is_c57d_plus ? 0x1014U : 0x4U));

    /* Verify Core's first covering kickoff precedes Window's first covering kickoff, and
     * NVDISP_WIN_SET_STORAGE precedes the sole WIN_UPDATE. */
    assert(core_update_first_kickoff_seq > 0U &&
           win_update_first_kickoff_seq[head] > core_update_first_kickoff_seq);
    assert(core_kickoff_seq > 0U && win_kickoff_seq[head] > core_kickoff_seq);
    assert(win_storage_writes == 1U && win_storage_payload == expect_storage);
    assert(win_update_writes == 1U && win_update_payload == 0x1U &&
           win_storage_put > 0U && win_storage_put < win_update_put &&
           win_update_put <= win_kicked_put[head] &&
           win_kicked_put[head] == dev.win_put[head]);
    for (u32 h = 0U; h < NV_RS_KMS_MAX_HEADS; h++) {{
        if (h != head)
            assert(win_kickoff_seq[h] == 0U && win_kicked_put[h] == 0U);
    }}

    /* Verify HBLANK_DELAY across every head address and zero payload inside submitted Core packet. */
    assert(hblank_delay_other_writes == 0U);
    for (u32 h = 0U; h < NV_RS_KMS_MAX_HEADS; h++) {{
        if (expect_hblank && h == head) {{
            assert(hblank_delay_writes[h] == 1U);
            assert(hblank_delay_payload[h] == 0U);
            assert(hblank_delay_put[h] > 0U && hblank_delay_put[h] < core_update_put);
        }} else {{
            assert(hblank_delay_writes[h] == 0U);
        }}
    }}
}}

int main(void) {{
    const u32 widths[] = {{ 640U, 1920U, 3840U, 16384U }};
    for (u32 wi = 0U; wi < 4U; wi++) {{
        run_full_commit_check(0xc37dU, 0xc37eU, 0U, widths[wi], false, 0x10U);
        run_full_commit_check(0xc57dU, 0xc57eU, 0U, widths[wi], false, 0x10U);
        run_full_commit_check(0xc67dU, 0xc67eU, 0U, widths[wi], true,  0x00U);
        run_full_commit_check(0xc77dU, 0xc77eU, 0U, widths[wi], true,  0x00U);
    }}
    /* Nonzero head fixtures (head 1): HBLANK_DELAY must target head 1 on C67D/C77D
     * and must NOT be written to any head on C37D/C57D. */
    run_full_commit_check(0xc37dU, 0xc37eU, 1U, 1920U, false, 0x10U);
    run_full_commit_check(0xc57dU, 0xc57eU, 1U, 1920U, false, 0x10U);
    run_full_commit_check(0xc67dU, 0xc67eU, 1U, 1920U, true,  0x00U);
    run_full_commit_check(0xc77dU, 0xc77eU, 1U, 1920U, true,  0x00U);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "hblank_delay_probe"
            subprocess.run(["cc", "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input=harness, text=True, check=True)
            subprocess.run([probe], cwd=tmp, check=True, timeout=15)

    def test_turing_c57x_detach_runtime_behavior(self):
        """Exercise real kms_hw_blank_window_sync + kms_hw_detach_head_core with stateful non-zero readl."""
        source = SOURCE.read_text()
        defines = "\n".join(line for line in source.splitlines() if line.startswith("#define NVDISP_"))
        c9_plus_fn = function(source, "static inline bool nvdisp_core_is_c9_plus(")
        poll_fn = function(source, "static bool nvdisp_poll_armed_eq(")
        iso0_fn = function(source, "static void kms_hw_push_window_iso0(")
        kick_fn = function(source, "static void kms_hw_kick_window_update(")
        blank_fn = function(source, "static bool kms_hw_blank_window_sync(")
        ca_indep_fn = function(source, "static void ca_independent_core_update(")
        detach_fn = function(source, "static bool kms_hw_detach_head_core(struct nv_rs_kms_device *dev, u32 head)\n{")
        cursor_disabled_fn = function(source, "static u32 nvdisp_cursor_ctrl_disabled(")
        cursor_size_fn = function(source, "static u32 nvdisp_cursor_size_code(")
        cursor_fn = function(source, "static void kms_hw_push_cursor_core(")

        harness = f"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define pr_warn_ratelimited(...) ((void)0)
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
{defines}
struct nv_rs_kms_memory {{ bool is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle; }};
struct nv_rs_modeset_dma_buf {{ void *cpu_va; }};
struct nv_rs_kms_head_state {{
    bool hw_active;
    bool hw_scanout_armed;
    bool hw_win_blanked;
    bool hw_win_blank_submitted;
    u32  hw_sor;
    u32  hw_sor_proto;
    bool hw_sor_claimed;
    bool crc_notifier_ready;
}};
struct nv_rs_kms_device {{
    bool hw_channels_ready;
    struct {{ u32 core_channel_class; u32 window_channel_class; u32 max_sors; }} caps;
    void __iomem *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb;
    u32 core_put;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    u32 detached_heads_since_reclaim;
}};
struct nv_rs_kms_head_commit {{ struct nv_rs_kms_memory *cursor_mem; u32 cursor_w; }};

static u32 mock_bar0_dummy[0x20000 / 4];
static u32 mock_armed_reads_before_zero = 0U;
static u32 mock_armed_read_count = 0U;
static bool mock_armed_stuck = false;
static u32 mock_armed_stuck_value = 0x12345678U;
static u32 mock_sleep_calls = 0U;
static unsigned int mock_sleep_a[256];
static unsigned int mock_sleep_b[256];
static u32 core_push_count = 0U;
static bool saw_win_kick = false;
static u32 win_kicked_put = 0U;
static u32 win_packet_start_put = 0U;
static u32 win_ctx_zero_put = 0U;
static u32 win_off_zero_put = 0U;
static u32 win_ctrl_zero_put = 0U;
static u32 win_update_count = 0U;
static u32 win_update_payload = 0xffffffffU;
static u32 win_update_put = 0U;
static bool win_iso0_nonzero = false;
static bool saw_valid_win_blank_packet = false;
static u32 win_valid_blank_put = 0U;
static bool saw_win_idle_ok = false;
static u32 win_idle_put = 0U;
static bool saw_core_kick = false;
static u32 core_kicked_put = 0U;
static u32 core_disp_id_writes = 0U;
static u32 core_disp_id_zero_put = 0U;
static u32 core_sor_zero_put = 0U;
static u32 core_update_writes = 0U;
static u32 core_update_zero_put = 0U;
static bool saw_core_idle_ok = false;
static u32 core_idle_put = 0U;
static u32 core_seq = 0U;
static u32 core_kick_seq = 0U;
static u32 core_idle_seq = 0U;
static bool saw_owner_none_write = false;
static bool saw_core_before_armed_zero = false;
static bool saw_sor_write = false;
static u32 last_sor_val = 0xffffffffU;

static u32 readl(const void *p) {{
    uintptr_t off = (uintptr_t)p - (uintptr_t)mock_bar0_dummy;
    if (off == NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_DMA_ISO0) {{
        if (!saw_win_idle_ok || !saw_valid_win_blank_packet ||
            win_valid_blank_put == 0U ||
            win_valid_blank_put != win_kicked_put ||
            win_idle_put != win_kicked_put)
            return 0xc0ffee01U;
        mock_armed_read_count++;
        if (mock_armed_stuck)
            return mock_armed_stuck_value;
        if (mock_armed_read_count <= mock_armed_reads_before_zero)
            return 0xc0ffee01U;
        return 0U;
    }}
    return 0U;
}}
static void usleep_range(unsigned int a, unsigned int b) {{
    assert(a <= b);
    if (mock_sleep_calls < (sizeof(mock_sleep_a) / sizeof(mock_sleep_a[0]))) {{
        mock_sleep_a[mock_sleep_calls] = a;
        mock_sleep_b[mock_sleep_calls] = b;
    }}
    mock_sleep_calls++;
}}
static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {{
    (void)c; (void)pb; (void)put; (void)n; return true;
}}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{
    *put += 8U;
    if (pb->cpu_va == (void *)0x2000) {{
        if (m == NVDISP_WIN_SET_CTX_DMA_ISO0) {{
            if (d == 0U)
                win_ctx_zero_put = *put;
            else
                win_iso0_nonzero = true;
        }} else if (m == NVDISP_WIN_SET_OFFSET_ISO0) {{
            if (d == 0U)
                win_off_zero_put = *put;
            else
                win_iso0_nonzero = true;
        }} else if (m == NVDISP_WIN_SET_CONTROL) {{
            if (d == 0U)
                win_ctrl_zero_put = *put;
            else
                win_iso0_nonzero = true;
        }} else if (m == NVDISP_WIN_UPDATE) {{
            if (win_update_count == 0U) {{
                win_update_put = *put;
                win_update_payload = d;
            }}
            win_update_count++;
        }}
    }} else if (pb->cpu_va == (void *)0x1000) {{
        core_push_count++;
        if (!saw_win_idle_ok || mock_armed_read_count <= mock_armed_reads_before_zero)
            saw_core_before_armed_zero = true;
        if (m >= NVDISP_CORE_WIN_SET_CTRL_BASE &&
            m < NVDISP_CORE_WIN_SET_CTRL_BASE + NV_RS_KMS_MAX_HEADS * 2U * 0x80U &&
            ((m - NVDISP_CORE_WIN_SET_CTRL_BASE) % 0x80U) == 0U)
            saw_owner_none_write = true;
        if (m == NVDISP_CORE_SOR_SET_CTRL_BASE + 1U * 0x20U) {{
            saw_sor_write = true;
            last_sor_val = d;
            if (d == 0U)
                core_sor_zero_put = *put;
        }}
        if (m == NVDISP_CORE_HEAD_BASE + NVDISP_HEAD_SET_DISPLAY_ID0) {{
            core_disp_id_writes++;
            if (d == 0U)
                core_disp_id_zero_put = *put;
        }}
        if (m == NVDISP_CORE_UPDATE) {{
            core_update_writes++;
            if (d == 0U)
                core_update_zero_put = *put;
        }}
    }}
}}
static void nvdisp_pb_kickoff(void *c, u32 put) {{
    uintptr_t off = (uintptr_t)c - (uintptr_t)mock_bar0_dummy;
    if (off == 0x10000U) {{
        saw_win_kick = true;
        win_kicked_put = put;
        if (!win_iso0_nonzero &&
            win_update_count == 1U &&
            win_update_payload == 0U &&
            win_ctx_zero_put > win_packet_start_put &&
            win_off_zero_put > win_packet_start_put &&
            win_ctrl_zero_put > win_packet_start_put &&
            win_update_put > win_ctx_zero_put &&
            win_update_put > win_off_zero_put &&
            win_update_put > win_ctrl_zero_put &&
            win_update_put <= put) {{
            saw_valid_win_blank_packet = true;
            win_valid_blank_put = put;
        }} else {{
            saw_valid_win_blank_packet = false;
            win_valid_blank_put = 0U;
        }}
        win_iso0_nonzero = false;
        win_update_count = 0U;
        win_update_payload = 0xffffffffU;
        win_packet_start_put = put;
    }} else if (off == 0U) {{
        saw_core_kick = true;
        core_kicked_put = put;
        core_kick_seq = ++core_seq;
    }}
}}
static bool mock_core_idle_fail = false;
static bool nvdisp_pb_wait_idle(void *c, u32 put) {{
    uintptr_t off = (uintptr_t)c - (uintptr_t)mock_bar0_dummy;
    if (off == 0x10000U) {{
        if (!saw_win_kick || put == 0U || put != win_kicked_put)
            return false;
        saw_win_idle_ok = true;
        win_idle_put = put;
        return true;
    }}
    if (off == 0U) {{
        if (!saw_core_kick || put == 0U || put != core_kicked_put)
            return false;
        if (mock_core_idle_fail)
            return false;
        saw_core_idle_ok = true;
        core_idle_put = put;
        core_idle_seq = ++core_seq;
        return true;
    }}
    return false;
}}

static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre_modeset) {{
    (void)d; (void)hs; (void)pre_modeset;
}}

{c9_plus_fn}
{poll_fn}
{cursor_size_fn}
{cursor_disabled_fn}
{cursor_fn}
{iso0_fn}
{kick_fn}
{blank_fn}
{ca_indep_fn}
{detach_fn}

int main(void) {{
    struct nv_rs_kms_device dev;
    memset(&dev, 0, sizeof(dev));
    dev.hw_channels_ready = true;
    dev.caps.core_channel_class = 0xc57dU;
    dev.caps.window_channel_class = 0xc57eU;
    dev.caps.max_sors = 4U;
    dev.disp_bar0 = (void __iomem *)mock_bar0_dummy;
    dev.core_pb.cpu_va = (void *)0x1000;
    dev.win_pb[0].cpu_va = (void *)0x2000;
    dev.win_ready[0] = true;

    /* 1. Non-zero ARMED ISO0 transitions to 0 on 4th poll after Window kickoff + idle ->
     * Window blanks before Core, no OWNER_NONE (WIN_SET_CTRL) emitted, SOR cleared cleanly. */
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_scanout_armed = true;
    dev.heads[0].hw_sor = 1U;
    dev.heads[0].hw_sor_proto = 8U;
    dev.heads[0].hw_sor_claimed = true;
    mock_armed_reads_before_zero = 3U;
    mock_armed_read_count = 0U;
    mock_armed_stuck = false;
    saw_win_kick = false;
    win_kicked_put = 0U;
    win_packet_start_put = 0U;
    win_ctx_zero_put = 0U;
    win_off_zero_put = 0U;
    win_ctrl_zero_put = 0U;
    win_update_count = 0U;
    win_update_payload = 0xffffffffU;
    win_update_put = 0U;
    win_iso0_nonzero = false;
    saw_valid_win_blank_packet = false;
    win_valid_blank_put = 0U;
    saw_win_idle_ok = false;
    win_idle_put = 0U;
    dev.detached_heads_since_reclaim = 0U;
    saw_core_kick = false;
    core_kicked_put = 0U;
    core_disp_id_writes = 0U;
    core_disp_id_zero_put = 0U;
    core_sor_zero_put = 0U;
    core_update_writes = 0U;
    core_update_zero_put = 0U;
    saw_core_idle_ok = false;
    core_idle_put = 0U;
    core_seq = 0U;
    core_kick_seq = 0U;
    core_idle_seq = 0U;
    assert(kms_hw_detach_head_core(&dev, 0U));
    assert(saw_win_kick && saw_valid_win_blank_packet && saw_win_idle_ok &&
           win_valid_blank_put == win_kicked_put &&
           win_idle_put == win_kicked_put &&
           win_kicked_put == dev.win_put[0]);
    assert(core_disp_id_writes == 1U && core_disp_id_zero_put > 0U);
    assert(saw_sor_write && last_sor_val == 0U && core_sor_zero_put > 0U);
    assert(core_update_writes == 1U && core_update_zero_put > core_disp_id_zero_put &&
           core_update_zero_put > core_sor_zero_put);
    assert(saw_core_kick && core_kicked_put >= core_update_zero_put &&
           core_kicked_put == dev.core_put);
    assert(saw_core_idle_ok && core_idle_put == core_kicked_put &&
           core_idle_seq > core_kick_seq);
    assert(mock_armed_read_count == 4U);
    assert(!saw_core_before_armed_zero);
    assert(!saw_owner_none_write);
    assert(!dev.heads[0].hw_sor_claimed && !dev.heads[0].hw_scanout_armed);
    assert((dev.detached_heads_since_reclaim & 1U) == 1U);

    /* 2. Stuck non-zero ARMED ISO0 on an armed-only head (hw_scanout_armed=true,
     * hw_active=false) submits a valid NULL Window packet, fails detach before ANY
     * Core push, and preserves both hw_scanout_armed and hw_sor_claimed for retry. */
    dev.win_put[0] = 0U;
    dev.core_put = 0U;
    dev.detached_heads_since_reclaim = 0U;
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_scanout_armed = true;
    dev.heads[0].hw_win_blanked = false;
    dev.heads[0].hw_sor = 1U;
    dev.heads[0].hw_sor_claimed = true;
    core_push_count = 0U;
    saw_win_kick = false;
    win_kicked_put = 0U;
    win_packet_start_put = 0U;
    win_ctx_zero_put = 0U;
    win_off_zero_put = 0U;
    win_ctrl_zero_put = 0U;
    win_update_count = 0U;
    win_update_payload = 0xffffffffU;
    win_update_put = 0U;
    win_iso0_nonzero = false;
    saw_valid_win_blank_packet = false;
    win_valid_blank_put = 0U;
    saw_win_idle_ok = false;
    win_idle_put = 0U;
    saw_core_kick = false;
    core_kicked_put = 0U;
    mock_armed_read_count = 0U;
    mock_armed_stuck = true;
    mock_armed_stuck_value = 0x12345678U;
    mock_sleep_calls = 0U;
    assert(!kms_hw_detach_head_core(&dev, 0U));
    assert(saw_win_kick && saw_valid_win_blank_packet && saw_win_idle_ok &&
           win_valid_blank_put == win_kicked_put &&
           win_idle_put == win_kicked_put &&
           win_kicked_put == dev.win_put[0]);
    assert(!dev.heads[0].hw_active && !dev.heads[0].hw_win_blanked);
    assert(dev.heads[0].hw_scanout_armed && dev.heads[0].hw_sor_claimed);
    assert((dev.detached_heads_since_reclaim & 1U) == 0U);
    assert(core_push_count == 0U && !saw_core_kick);
    assert(mock_armed_read_count == 201U);
    assert(mock_sleep_calls == 200U);
    for (u32 si = 0U; si < mock_sleep_calls; si++)
        assert(mock_sleep_a[si] == 500U && mock_sleep_b[si] == 1000U);

    /* 3. Stuck ISO0 value 0x00000100 (zero low byte) must fail detach with zero Core pushes
     * and obey the exact 200-request / 500-1000 us sleep budget. */
    dev.win_put[0] = 0U;
    dev.core_put = 0U;
    dev.detached_heads_since_reclaim = 0U;
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_scanout_armed = true;
    dev.heads[0].hw_win_blanked = false;
    dev.heads[0].hw_sor = 1U;
    dev.heads[0].hw_sor_claimed = true;
    core_push_count = 0U;
    saw_win_kick = false;
    win_kicked_put = 0U;
    win_packet_start_put = 0U;
    win_ctx_zero_put = 0U;
    win_off_zero_put = 0U;
    win_ctrl_zero_put = 0U;
    win_update_count = 0U;
    win_update_payload = 0xffffffffU;
    win_update_put = 0U;
    win_iso0_nonzero = false;
    saw_valid_win_blank_packet = false;
    win_valid_blank_put = 0U;
    saw_win_idle_ok = false;
    win_idle_put = 0U;
    saw_core_kick = false;
    core_kicked_put = 0U;
    mock_armed_read_count = 0U;
    mock_armed_stuck = true;
    mock_armed_stuck_value = 0x00000100U;
    mock_sleep_calls = 0U;
    assert(!kms_hw_detach_head_core(&dev, 0U));
    assert((dev.detached_heads_since_reclaim & 1U) == 0U);
    assert(core_push_count == 0U && !saw_core_kick);
    assert(mock_armed_read_count == 201U);
    assert(mock_sleep_calls == 200U);
    for (u32 si = 0U; si < mock_sleep_calls; si++)
        assert(mock_sleep_a[si] == 500U && mock_sleep_b[si] == 1000U);

    /* 4. PRRT_kwDOV-kH5s7FXX0X: Valid Window blank + Core kickoff whose Core idle wait times out
     * MUST return false, preserve hw_win_blanked, hw_scanout_armed, and hw_sor_claimed, and leave
     * detached_heads_since_reclaim clear; retry with Core idle succeeding sets the reclaim bit! */
    dev.win_put[0] = 0U;
    dev.core_put = 0U;
    dev.detached_heads_since_reclaim = 0U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_scanout_armed = true;
    dev.heads[0].hw_win_blanked = false;
    dev.heads[0].hw_sor = 1U;
    dev.heads[0].hw_sor_proto = 8U;
    dev.heads[0].hw_sor_claimed = true;
    mock_armed_reads_before_zero = 1U;
    mock_armed_read_count = 0U;
    mock_armed_stuck = false;
    saw_win_kick = false; win_kicked_put = 0U; win_packet_start_put = 0U;
    win_ctx_zero_put = 0U; win_off_zero_put = 0U; win_ctrl_zero_put = 0U;
    win_update_count = 0U; win_update_payload = 0xffffffffU; win_update_put = 0U;
    win_iso0_nonzero = false; saw_valid_win_blank_packet = false; win_valid_blank_put = 0U;
    saw_win_idle_ok = false; win_idle_put = 0U;
    saw_core_kick = false; core_kicked_put = 0U; core_update_writes = 0U;
    saw_core_idle_ok = false; core_idle_put = 0U;
    mock_core_idle_fail = true;
    assert(!kms_hw_detach_head_core(&dev, 0U));
    assert(saw_win_kick && saw_win_idle_ok && saw_core_kick && !saw_core_idle_ok);
    assert(dev.heads[0].hw_win_blanked && dev.heads[0].hw_scanout_armed && dev.heads[0].hw_sor_claimed);
    assert((dev.detached_heads_since_reclaim & 1U) == 0U);
    mock_core_idle_fail = false;
    saw_win_kick = false; saw_core_kick = false; saw_core_idle_ok = false;
    assert(kms_hw_detach_head_core(&dev, 0U));
    assert(!saw_win_kick && saw_core_kick && saw_core_idle_ok);
    assert(!dev.heads[0].hw_win_blanked && !dev.heads[0].hw_scanout_armed && !dev.heads[0].hw_sor_claimed);
    assert((dev.detached_heads_since_reclaim & 1U) == 1U);

    /* 4. Stuck ISO0 value 0x00010000 (zero low halfword) must also fail detach with zero
     * Core pushes and obey the exact 200-request / 500-1000 us sleep budget. */
    dev.win_put[0] = 0U;
    dev.core_put = 0U;
    dev.detached_heads_since_reclaim = 0U;
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_scanout_armed = true;
    dev.heads[0].hw_win_blanked = false;
    dev.heads[0].hw_sor = 1U;
    dev.heads[0].hw_sor_claimed = true;
    core_push_count = 0U;
    saw_win_kick = false;
    win_kicked_put = 0U;
    win_packet_start_put = 0U;
    win_ctx_zero_put = 0U;
    win_off_zero_put = 0U;
    win_ctrl_zero_put = 0U;
    win_update_count = 0U;
    win_update_payload = 0xffffffffU;
    win_update_put = 0U;
    win_iso0_nonzero = false;
    saw_valid_win_blank_packet = false;
    win_valid_blank_put = 0U;
    saw_win_idle_ok = false;
    win_idle_put = 0U;
    saw_core_kick = false;
    core_kicked_put = 0U;
    mock_armed_read_count = 0U;
    mock_armed_stuck = true;
    mock_armed_stuck_value = 0x00010000U;
    mock_sleep_calls = 0U;
    assert(!kms_hw_detach_head_core(&dev, 0U));
    assert((dev.detached_heads_since_reclaim & 1U) == 0U);
    assert(core_push_count == 0U && !saw_core_kick);
    assert(mock_armed_read_count == 201U);
    assert(mock_sleep_calls == 200U);
    for (u32 si = 0U; si < mock_sleep_calls; si++)
        assert(mock_sleep_a[si] == 500U && mock_sleep_b[si] == 1000U);

    /* 4. PRRT_kwDOV-kH5s7FXX0X: Valid Window blank + Core kickoff whose Core idle wait times out
     * MUST return false, preserve hw_win_blanked, hw_scanout_armed, and hw_sor_claimed, and leave
     * detached_heads_since_reclaim clear; retry with Core idle succeeding sets the reclaim bit! */
    dev.win_put[0] = 0U;
    dev.core_put = 0U;
    dev.detached_heads_since_reclaim = 0U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_scanout_armed = true;
    dev.heads[0].hw_win_blanked = false;
    dev.heads[0].hw_sor = 1U;
    dev.heads[0].hw_sor_proto = 8U;
    dev.heads[0].hw_sor_claimed = true;
    mock_armed_reads_before_zero = 1U;
    mock_armed_read_count = 0U;
    mock_armed_stuck = false;
    saw_win_kick = false; win_kicked_put = 0U; win_packet_start_put = 0U;
    win_ctx_zero_put = 0U; win_off_zero_put = 0U; win_ctrl_zero_put = 0U;
    win_update_count = 0U; win_update_payload = 0xffffffffU; win_update_put = 0U;
    win_iso0_nonzero = false; saw_valid_win_blank_packet = false; win_valid_blank_put = 0U;
    saw_win_idle_ok = false; win_idle_put = 0U;
    saw_core_kick = false; core_kicked_put = 0U; core_update_writes = 0U;
    saw_core_idle_ok = false; core_idle_put = 0U;
    mock_core_idle_fail = true;
    assert(!kms_hw_detach_head_core(&dev, 0U));
    assert(saw_win_kick && saw_win_idle_ok && saw_core_kick && !saw_core_idle_ok);
    assert(dev.heads[0].hw_win_blanked && dev.heads[0].hw_scanout_armed && dev.heads[0].hw_sor_claimed);
    assert((dev.detached_heads_since_reclaim & 1U) == 0U);
    mock_core_idle_fail = false;
    saw_win_kick = false; saw_core_kick = false; saw_core_idle_ok = false;
    assert(kms_hw_detach_head_core(&dev, 0U));
    assert(!saw_win_kick && saw_core_kick && saw_core_idle_ok);
    assert(!dev.heads[0].hw_win_blanked && !dev.heads[0].hw_scanout_armed && !dev.heads[0].hw_sor_claimed);
    assert((dev.detached_heads_since_reclaim & 1U) == 1U);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "c57x_detach_probe"
            subprocess.run(["cc", "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input=harness, text=True, check=True)
            subprocess.run([probe], cwd=tmp, check=True, timeout=15)

    def test_scanout_backing_releases_once_head_core_detach_confirmed(self) -> None:
        src = SOURCE.read_text(encoding="utf-8")
        stopped_fn = function(src, "static bool kms_head_scanout_confirmed_stopped_locked(")
        retain_fn = function(src, "static void kms_retain_scanout_backing(")
        collect_fn = function(src, "static void kms_collect_recovered_scanout_backing_locked(")
        commit_fn = function(src, "static int kms_commit_head(")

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
#define NV_RS_KMS_MAX_HEADS 4U
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD(name) struct list_head name = {{ &(name), &(name) }}
static inline void INIT_LIST_HEAD(struct list_head *h) {{ h->next = h; h->prev = h; }}
static inline bool list_empty(const struct list_head *h) {{ return h->next == h; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}}
static inline void list_del(struct list_head *e) {{ e->prev->next = e->next; e->next->prev = e->prev; }}
static inline void list_del_init(struct list_head *e) {{ list_del(e); INIT_LIST_HEAD(e); }}
static struct list_head *watch_mem_list = NULL;
static struct list_head *watch_retained_mems = NULL;
static unsigned int mem_list_walks = 0U;
static unsigned int retained_mems_walks = 0U;
static inline void count_list_walk(const struct list_head *h) {{
    if (h == watch_mem_list)
        mem_list_walks++;
    if (h == watch_retained_mems)
        retained_mems_walks++;
}}
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (count_list_walk(head), \\
         pos = container_of((head)->next, __typeof__(*pos), member), \\
         n = container_of(pos->member.next, __typeof__(*pos), member); \\
         &pos->member != (head); \\
         pos = n, n = container_of(n->member.next, __typeof__(*n), member))

struct device {{ int refs; }};
struct sg_table {{ int dummy; }};
static struct device *get_device(struct device *d) {{ if (d) d->refs++; return d; }}
typedef struct {{ unsigned int refs; }} refcount_t;
static void refcount_inc(refcount_t *r) {{ r->refs++; }}

#define __iomem
static int nv_rs_kms_lock = 0;
static void mutex_lock(int *m) {{ assert(*m == 0); (*m)++; }}
static void mutex_unlock(int *m) {{ assert(*m == 1); (*m)--; }}

struct nv_rs_kms_mode_timings {{ u32 pixel_clock_khz; }};
struct nv_rs_kms_head_commit {{
    u32 head, dpy_id;
    u8 enable, primary_submitted, cursor_submitted;
    u64 primary_submit_seq, cursor_submit_seq;
    struct nv_rs_kms_mode_timings mode;
}};
struct nv_rs_kms_head_state {{
    bool active, hw_active, hw_scanout_armed, hw_detach_pending, hw_disable_cleanup_pending;
    u32 dpy_id;
    u64 flip_seq;
    u64 win_submit_seq, win_latched_seq, cur_submit_seq, cur_latched_seq;
    struct nv_rs_kms_mode_timings mode;
}};
struct nv_rs_kms_memory {{ u32 refcount; }};
struct nv_rs_kms_mem_entry {{
    struct list_head link;
    struct list_head retained_scanout_link;
    struct nv_rs_kms_memory mem;
    bool retained_scanout;
    u32 retained_scanout_head_mask;
    struct sg_table *sysmem_dma_sgt;
    struct device *sysmem_dma_dev;
}};
struct nv_rs_kms_prime_pin {{
    struct list_head link;
    refcount_t refs;
    bool retained;
    u32 retained_head_mask;
}};
struct nv_rs_kms_device {{
    u32 h_client, num_heads;
    u32 detached_heads_since_reclaim;
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    u64 core_pb_lap, win_pb_lap[NV_RS_KMS_MAX_HEADS];
    int commit_lock;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list;
    struct list_head retained_scanout_mems;
    struct list_head retained_prime_pins;
}};

static int mock_hw_commit_rc = 0;
static int mock_hw_commit_clear_detach_head = -1;
static int mock_hw_commit_rearm_head = -1;
static int mock_free_mem_calls = 0;
static int mock_pin_put_calls = 0;
static struct nv_rs_kms_mem_entry *mock_freed_mems[8];
static struct sg_table *mock_freed_sgts[8];
static struct device *mock_freed_dma_devs[8];
static struct nv_rs_kms_mem_entry *mock_last_freed_mem = NULL;
static struct sg_table *mock_last_freed_sgt = NULL;
static struct device *mock_last_freed_dma_dev = NULL;
static struct nv_rs_kms_prime_pin *mock_last_put_pin = NULL;
static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *d) {{ (void)d; }}
static u64 kms_record_win_submit_locked(struct nv_rs_kms_device *d, u32 head) {{ return ++d->heads[head].win_submit_seq; }}
static u64 kms_record_cur_submit_locked(struct nv_rs_kms_device *d, u32 head) {{ return ++d->heads[head].cur_submit_seq; }}
static bool nvdisp_pb_wait_idle(void __iomem *c, u32 put) {{ (void)c; (void)put; return true; }}
static int kms_hw_commit_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_commit *c,
                              void __iomem **out_wait_win_ctrl, u32 *out_wait_win_put) {{
    (void)c;
    if (out_wait_win_ctrl) *out_wait_win_ctrl = NULL;
    if (out_wait_win_put) *out_wait_win_put = 0;
    assert(d->commit_lock == 1 && nv_rs_kms_lock == 0);
    if (mock_hw_commit_clear_detach_head >= 0) {{
        u32 h = (u32)mock_hw_commit_clear_detach_head;
        d->heads[h].hw_active = false;
        d->heads[h].hw_scanout_armed = false;
        d->heads[h].hw_detach_pending = false;
        d->detached_heads_since_reclaim |= (1U << h);
    }}
    if (mock_hw_commit_rearm_head >= 0) {{
        u32 h = (u32)mock_hw_commit_rearm_head;
        d->heads[h].hw_detach_pending = false;
        d->heads[h].hw_active = true;
        d->heads[h].hw_scanout_armed = true;
        d->detached_heads_since_reclaim |= (1U << h);
    }}
    return mock_hw_commit_rc;
}}
static void kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {{
    (void)d;
    assert(nv_rs_kms_lock == 0); /* Must release outside nv_rs_kms_lock */
    assert(mock_free_mem_calls < 8);
    mock_freed_mems[mock_free_mem_calls] = e;
    mock_freed_sgts[mock_free_mem_calls] = e->sysmem_dma_sgt;
    mock_freed_dma_devs[mock_free_mem_calls] = e->sysmem_dma_dev;
    mock_free_mem_calls++;
    mock_last_freed_mem = e;
    mock_last_freed_sgt = e->sysmem_dma_sgt;
    mock_last_freed_dma_dev = e->sysmem_dma_dev;
}}
static void kms_prime_pin_put(struct nv_rs_kms_prime_pin *p) {{
    assert(nv_rs_kms_lock == 0); /* Must release outside nv_rs_kms_lock */
    assert(p->refs.refs > 0);
    p->refs.refs--;
    mock_pin_put_calls++;
    mock_last_put_pin = p;
}}

{stopped_fn}
{retain_fn}
{collect_fn}
{commit_fn}

int main(void) {{
    struct nv_rs_kms_device dev;
    struct device dma_dev = {{ .refs = 1 }};
    struct sg_table sgt0 = {{ 1 }}, sgt1 = {{ 2 }};
    struct sg_table *sgt_ptr = &sgt0;
    struct nv_rs_kms_mem_entry mem0, mem1;
    struct nv_rs_kms_prime_pin pin0, pin1;
    struct nv_rs_kms_head_commit commit;

    memset(&dev, 0, sizeof(dev));
    dev.num_heads = 2U;
    INIT_LIST_HEAD(&dev.mem_list);
    INIT_LIST_HEAD(&dev.retained_scanout_mems);
    INIT_LIST_HEAD(&dev.retained_prime_pins);

    /* Case 1: Core detach already confirmed on head 0 (hw_disable_cleanup_pending=true,
     * hw_active=hw_scanout_armed=hw_detach_pending=false): kms_retain_scanout_backing
     * MUST NOT pin memory, PRIME, or consume dma_sgt_io! */
    memset(&mem0, 0, sizeof(mem0));
    INIT_LIST_HEAD(&mem0.link);
    mem0.mem.refcount = 1U;
    list_add_tail(&mem0.link, &dev.mem_list);
    memset(&pin0, 0, sizeof(pin0));
    INIT_LIST_HEAD(&pin0.link);
    pin0.refs.refs = 1U;
    dev.heads[0].hw_disable_cleanup_pending = true;
    kms_retain_scanout_backing(&dev, 0U, &mem0.mem, &pin0, &sgt_ptr, &dma_dev);
    assert(!mem0.retained_scanout && mem0.retained_scanout_head_mask == 0U && mem0.mem.refcount == 1U);
    assert(!pin0.retained && pin0.retained_head_mask == 0U && pin0.refs.refs == 1U);
    assert(sgt_ptr == &sgt0 && mem0.sysmem_dma_sgt == NULL && dma_dev.refs == 1);

    /* Case 2: Both head 0 and head 1 have unconfirmed detach -> retention pins both.
     * Then head 0 becomes confirmed stopped WITHOUT setting detached_heads_since_reclaim
     * (e.g. cleanup-only disable retry), while head 1 remains hw_detach_pending=true.
     * kms_commit_head() MUST release head 0's mem0/pin0 outside nv_rs_kms_lock and
     * leave head 1's mem1/pin1 pinned! */
    memset(&mem1, 0, sizeof(mem1));
    INIT_LIST_HEAD(&mem1.link);
    mem1.mem.refcount = 1U;
    list_add_tail(&mem1.link, &dev.mem_list);
    memset(&pin1, 0, sizeof(pin1));
    INIT_LIST_HEAD(&pin1.link);
    pin1.refs.refs = 1U;

    dev.heads[0].hw_detach_pending = true;
    dev.heads[1].hw_detach_pending = true;
    kms_retain_scanout_backing(&dev, 0U, &mem0.mem, &pin0, &sgt_ptr, &dma_dev);
    assert(sgt_ptr == NULL && mem0.sysmem_dma_sgt == &sgt0 &&
           mem0.sysmem_dma_dev == &dma_dev && dma_dev.refs == 2);
    sgt_ptr = &sgt1;
    kms_retain_scanout_backing(&dev, 1U, &mem1.mem, &pin1, &sgt_ptr, &dma_dev);
    assert(sgt_ptr == NULL && mem1.sysmem_dma_sgt == &sgt1 &&
           mem1.sysmem_dma_dev == &dma_dev && dma_dev.refs == 3);
    assert(mem0.retained_scanout && mem0.retained_scanout_head_mask == 1U && mem0.mem.refcount == 2U);
    assert(pin0.retained && pin0.retained_head_mask == 1U && pin0.refs.refs == 2U);
    assert(mem1.retained_scanout && mem1.retained_scanout_head_mask == 2U && mem1.mem.refcount == 2U);
    assert(pin1.retained && pin1.retained_head_mask == 2U && pin1.refs.refs == 2U);

    /* Simulate DRM having dropped its own FB ref so only KMS retention holds mem0/mem1. */
    mem0.mem.refcount--;
    mem1.mem.refcount--;

    /* Head 0 is now confirmed stopped; detached_heads_since_reclaim == 0 (cleanup-only disable). */
    dev.heads[0].hw_detach_pending = false;
    dev.heads[0].hw_disable_cleanup_pending = false;
    dev.detached_heads_since_reclaim = 0U;
    memset(&commit, 0, sizeof(commit));
    commit.head = 0U;
    commit.enable = 0U;
    mock_hw_commit_rc = 0;
    assert(kms_commit_head(&dev, &commit) == 0);
    assert(mock_free_mem_calls == 1 && mock_last_freed_mem == &mem0);
    assert(mock_last_freed_sgt == &sgt0 && mock_last_freed_dma_dev == &dma_dev);
    assert(mock_pin_put_calls == 1 && mock_last_put_pin == &pin0 && pin0.refs.refs == 1U);
    assert(!mem0.retained_scanout && mem0.retained_scanout_head_mask == 0U && mem0.mem.refcount == 0U);
    assert(mem1.sysmem_dma_sgt == &sgt1 && mem1.sysmem_dma_dev == &dma_dev);
    assert(!pin0.retained && pin0.retained_head_mask == 0U);
    assert(mem1.retained_scanout && mem1.retained_scanout_head_mask == 2U && mem1.mem.refcount == 1U);
    assert(pin1.retained && pin1.retained_head_mask == 2U && pin1.refs.refs == 2U);

    /* Case 3: Armed-only head (hw_scanout_armed=true, hw_active=false, hw_detach_pending=false):
     * retain MUST take ownership and collection MUST leave it retained while armed. */
    struct nv_rs_kms_mem_entry mem_armed;
    struct nv_rs_kms_prime_pin pin_armed;
    struct sg_table sgt_armed = {{ 3 }};
    memset(&mem_armed, 0, sizeof(mem_armed));
    INIT_LIST_HEAD(&mem_armed.link);
    mem_armed.mem.refcount = 1U;
    list_add_tail(&mem_armed.link, &dev.mem_list);
    memset(&pin_armed, 0, sizeof(pin_armed));
    INIT_LIST_HEAD(&pin_armed.link);
    pin_armed.refs.refs = 1U;
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_detach_pending = false;
    dev.heads[0].hw_scanout_armed = true;
    sgt_ptr = &sgt_armed;
    kms_retain_scanout_backing(&dev, 0U, &mem_armed.mem, &pin_armed, &sgt_ptr, &dma_dev);
    assert(sgt_ptr == NULL && mem_armed.sysmem_dma_sgt == &sgt_armed);
    assert(mem_armed.retained_scanout && mem_armed.retained_scanout_head_mask == 1U && mem_armed.mem.refcount == 2U);
    assert(pin_armed.retained && pin_armed.retained_head_mask == 1U && pin_armed.refs.refs == 2U);
    mem_armed.mem.refcount--;
    mock_hw_commit_clear_detach_head = -1;
    mock_hw_commit_rc = 0;
    assert(kms_commit_head(&dev, &commit) == 0);
    assert(mock_free_mem_calls == 1 && mock_pin_put_calls == 1);
    assert(mem_armed.retained_scanout && mem_armed.retained_scanout_head_mask == 1U && mem_armed.mem.refcount == 1U);
    assert(pin_armed.retained && pin_armed.retained_head_mask == 1U && pin_armed.refs.refs == 2U);

    /* Case 4: Detach confirmed during kms_hw_commit_head() followed by -EBUSY cleanup error:
     * kms_commit_head() MUST still return -EBUSY AND release head 0's retained backing. */
    dev.heads[0].hw_scanout_armed = false;
    dev.heads[0].hw_detach_pending = true;
    mock_hw_commit_clear_detach_head = 0;
    mock_hw_commit_rc = -EBUSY;
    assert(kms_commit_head(&dev, &commit) == -EBUSY);
    assert((dev.detached_heads_since_reclaim & 1U) == 0U);
    assert(mock_free_mem_calls == 2 && mock_last_freed_mem == &mem_armed);
    assert(mock_last_freed_sgt == &sgt_armed && mock_last_freed_dma_dev == &dma_dev);
    assert(mock_pin_put_calls == 2 && mock_last_put_pin == &pin_armed && pin_armed.refs.refs == 1U);
    assert(!mem_armed.retained_scanout && mem_armed.retained_scanout_head_mask == 0U && mem_armed.mem.refcount == 0U);
    assert(!pin_armed.retained && pin_armed.retained_head_mask == 0U);
    mock_hw_commit_clear_detach_head = -1;

    /* Case 5: Shared backing retained on BOTH head 0 and head 1: stopping head 0 clears ONLY
     * head 0's bit (backing stays retained); stopping head 1 releases the backing exactly once. */
    struct nv_rs_kms_mem_entry mem_shared;
    struct nv_rs_kms_prime_pin pin_shared;
    struct sg_table sgt_shared = {{ 4 }};
    memset(&mem_shared, 0, sizeof(mem_shared));
    INIT_LIST_HEAD(&mem_shared.link);
    mem_shared.mem.refcount = 1U;
    list_add_tail(&mem_shared.link, &dev.mem_list);
    memset(&pin_shared, 0, sizeof(pin_shared));
    INIT_LIST_HEAD(&pin_shared.link);
    pin_shared.refs.refs = 1U;
    dev.heads[0].hw_detach_pending = true;
    dev.heads[1].hw_detach_pending = true;
    sgt_ptr = &sgt_shared;
    kms_retain_scanout_backing(&dev, 0U, &mem_shared.mem, &pin_shared, &sgt_ptr, &dma_dev);
    kms_retain_scanout_backing(&dev, 1U, &mem_shared.mem, &pin_shared, &sgt_ptr, &dma_dev);
    assert(sgt_ptr == NULL && mem_shared.sysmem_dma_sgt == &sgt_shared);
    assert(mem_shared.retained_scanout && mem_shared.retained_scanout_head_mask == 3U && mem_shared.mem.refcount == 2U);
    assert(pin_shared.retained && pin_shared.retained_head_mask == 3U && pin_shared.refs.refs == 2U);
    mem_shared.mem.refcount--;

    /* Stop head 0 only -> bit 0 clears, bit 1 stays, zero additional releases. */
    dev.heads[0].hw_detach_pending = false;
    mock_hw_commit_rc = 0;
    assert(kms_commit_head(&dev, &commit) == 0);
    assert(mock_free_mem_calls == 2 && mock_pin_put_calls == 2);
    assert(mem_shared.retained_scanout && mem_shared.retained_scanout_head_mask == 2U && mem_shared.mem.refcount == 1U);
    assert(pin_shared.retained && pin_shared.retained_head_mask == 2U && pin_shared.refs.refs == 2U);

    /* Stop head 1 -> releases mem1/pin1 (from Case 2) and mem_shared/pin_shared once each. */
    dev.heads[1].hw_detach_pending = false;
    commit.head = 1U;
    assert(kms_commit_head(&dev, &commit) == 0);
    assert(mock_free_mem_calls == 4 && mock_pin_put_calls == 4);
    {{
        int saw_mem1 = 0, saw_mem_shared = 0;
        for (int fi = 2; fi < 4; fi++) {{
            if (mock_freed_mems[fi] == &mem1) {{
                assert(mock_freed_sgts[fi] == &sgt1 && mock_freed_dma_devs[fi] == &dma_dev);
                saw_mem1++;
            }} else if (mock_freed_mems[fi] == &mem_shared) {{
                assert(mock_freed_sgts[fi] == &sgt_shared && mock_freed_dma_devs[fi] == &dma_dev);
                saw_mem_shared++;
            }}
        }}
        assert(saw_mem1 == 1 && saw_mem_shared == 1);
    }}
    assert(!mem_shared.retained_scanout && mem_shared.retained_scanout_head_mask == 0U && mem_shared.mem.refcount == 0U);
    assert(!pin_shared.retained && pin_shared.retained_head_mask == 0U && pin_shared.refs.refs == 1U);
    assert(!mem1.retained_scanout && mem1.retained_scanout_head_mask == 0U && mem1.mem.refcount == 0U);
    assert(!pin1.retained && pin1.retained_head_mask == 0U && pin1.refs.refs == 1U);

    /* Case 6: Successful detach-and-rearm during kms_hw_commit_head() (head 0 confirms
     * detach and re-arms hw_active/hw_scanout_armed before collection, so the stopped-head
     * fallback does NOT apply): kms_commit_head() MUST consume bit 0 of
     * detached_heads_since_reclaim and release the old backing + PRIME pin exactly once. */
    struct nv_rs_kms_mem_entry mem_rearm;
    struct nv_rs_kms_prime_pin pin_rearm;
    struct sg_table sgt_rearm = {{ 5 }};
    memset(&mem_rearm, 0, sizeof(mem_rearm));
    INIT_LIST_HEAD(&mem_rearm.link);
    mem_rearm.mem.refcount = 1U;
    list_add_tail(&mem_rearm.link, &dev.mem_list);
    memset(&pin_rearm, 0, sizeof(pin_rearm));
    INIT_LIST_HEAD(&pin_rearm.link);
    pin_rearm.refs.refs = 1U;
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_scanout_armed = false;
    dev.heads[0].hw_detach_pending = true;
    sgt_ptr = &sgt_rearm;
    kms_retain_scanout_backing(&dev, 0U, &mem_rearm.mem, &pin_rearm, &sgt_ptr, &dma_dev);
    assert(sgt_ptr == NULL && mem_rearm.sysmem_dma_sgt == &sgt_rearm);
    assert(mem_rearm.retained_scanout && mem_rearm.retained_scanout_head_mask == 1U && mem_rearm.mem.refcount == 2U);
    assert(pin_rearm.retained && pin_rearm.retained_head_mask == 1U && pin_rearm.refs.refs == 2U);
    mem_rearm.mem.refcount--;

    commit.head = 0U;
    commit.enable = 1U;
    mock_hw_commit_rearm_head = 0;
    mock_hw_commit_rc = 0;
    assert(kms_commit_head(&dev, &commit) == 0);
    mock_hw_commit_rearm_head = -1;
    assert(dev.heads[0].hw_active && dev.heads[0].hw_scanout_armed && !dev.heads[0].hw_detach_pending);
    assert((dev.detached_heads_since_reclaim & 1U) == 0U);
    assert(mock_free_mem_calls == 5 && mock_last_freed_mem == &mem_rearm);
    assert(mock_last_freed_sgt == &sgt_rearm && mock_last_freed_dma_dev == &dma_dev);
    assert(mock_pin_put_calls == 5 && mock_last_put_pin == &pin_rearm && pin_rearm.refs.refs == 1U);
    assert(!mem_rearm.retained_scanout && mem_rearm.retained_scanout_head_mask == 0U && mem_rearm.mem.refcount == 0U);
    assert(!pin_rearm.retained && pin_rearm.retained_head_mask == 0U);
    assert(list_empty(&dev.retained_scanout_mems) && list_empty(&dev.retained_prime_pins));

    /* Case 7: Keep dev->mem_list walks off the page-flip path.
     * With ordinary non-retained GEM allocations on dev.mem_list and unused heads
     * present:
     * (a) An ordinary Window-only flip with nothing retained does zero list walks.
     * (b) Even while another head holds a retained scanout entry, a flip never walks
     *     dev.mem_list (only dev.retained_scanout_mems when a stopped head exists).
     * (c) A cleanup-only disable (detached_heads_since_reclaim == 0) still reclaims
     *     the retained entry off dev.retained_scanout_mems without walking dev.mem_list,
     *     and subsequent flips return to zero list walks. */
    {{
        struct nv_rs_kms_mem_entry gem0, gem1, mem_ret;
        struct sg_table sgt_ret = {{ 6 }};

        memset(&gem0, 0, sizeof(gem0));
        INIT_LIST_HEAD(&gem0.link);
        INIT_LIST_HEAD(&gem0.retained_scanout_link);
        gem0.mem.refcount = 1U;
        list_add_tail(&gem0.link, &dev.mem_list);

        memset(&gem1, 0, sizeof(gem1));
        INIT_LIST_HEAD(&gem1.link);
        INIT_LIST_HEAD(&gem1.retained_scanout_link);
        gem1.mem.refcount = 1U;
        list_add_tail(&gem1.link, &dev.mem_list);

        dev.num_heads = 3U;
        dev.heads[0].hw_active = true;
        dev.heads[0].hw_scanout_armed = true;
        dev.heads[0].hw_detach_pending = false;
        dev.heads[1].hw_active = false;
        dev.heads[1].hw_scanout_armed = false;
        dev.heads[1].hw_detach_pending = false;
        dev.heads[2].hw_active = false;
        dev.heads[2].hw_scanout_armed = false;
        dev.heads[2].hw_detach_pending = false;
        dev.detached_heads_since_reclaim = 0U;

        watch_mem_list = &dev.mem_list;
        watch_retained_mems = &dev.retained_scanout_mems;
        mem_list_walks = 0U;
        retained_mems_walks = 0U;

        /* (a) Ordinary Window-only flip on head 0 with unused heads 1 & 2. */
        commit.head = 0U;
        commit.enable = 1U;
        mock_hw_commit_rc = 0;
        assert(kms_commit_head(&dev, &commit) == 0);
        assert(mem_list_walks == 0U && retained_mems_walks == 0U);
        assert(gem0.mem.refcount == 1U && gem1.mem.refcount == 1U);

        /* (b) Head 1 retains mem_ret while head 0 flips and head 2 is unused:
         * dev.mem_list is STILL never walked; only dev.retained_scanout_mems is checked. */
        memset(&mem_ret, 0, sizeof(mem_ret));
        INIT_LIST_HEAD(&mem_ret.link);
        INIT_LIST_HEAD(&mem_ret.retained_scanout_link);
        mem_ret.mem.refcount = 1U;
        list_add_tail(&mem_ret.link, &dev.mem_list);
        dev.heads[1].hw_detach_pending = true;
        sgt_ptr = &sgt_ret;
        kms_retain_scanout_backing(&dev, 1U, &mem_ret.mem, NULL, &sgt_ptr, &dma_dev);
        assert(mem_ret.retained_scanout && mem_ret.retained_scanout_head_mask == 2U);
        assert(!list_empty(&dev.retained_scanout_mems));
        mem_ret.mem.refcount--; /* user drops its ref; only retention remains */

        mem_list_walks = 0U;
        retained_mems_walks = 0U;
        assert(kms_commit_head(&dev, &commit) == 0);
        assert(mem_list_walks == 0U && retained_mems_walks == 1U);
        assert(mem_ret.retained_scanout && mem_ret.retained_scanout_head_mask == 2U &&
               mem_ret.mem.refcount == 1U && mock_free_mem_calls == 5);

        /* (c) Cleanup-only disable on head 1 (confirmed stopped, no new detach bit):
         * reclaims mem_ret without walking dev.mem_list. */
        dev.heads[1].hw_detach_pending = false;
        dev.detached_heads_since_reclaim = 0U;
        mem_list_walks = 0U;
        retained_mems_walks = 0U;
        commit.head = 1U;
        commit.enable = 0U;
        assert(kms_commit_head(&dev, &commit) == 0);
        assert(mem_list_walks == 0U && retained_mems_walks == 1U);
        assert(mock_free_mem_calls == 6 && mock_last_freed_mem == &mem_ret);
        assert(!mem_ret.retained_scanout && mem_ret.retained_scanout_head_mask == 0U &&
               mem_ret.mem.refcount == 0U && list_empty(&dev.retained_scanout_mems));

        /* Next ordinary Window-only flip returns to zero walks on both lists. */
        mem_list_walks = 0U;
        retained_mems_walks = 0U;
        commit.head = 0U;
        commit.enable = 1U;
        assert(kms_commit_head(&dev, &commit) == 0);
        assert(mem_list_walks == 0U && retained_mems_walks == 0U);
        assert(gem0.mem.refcount == 1U && gem1.mem.refcount == 1U);
        assert(!list_empty(&dev.mem_list));
    }}
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "scanout_backing_probe"
            subprocess.run(["cc", "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input=harness, text=True, check=True)
            subprocess.run([probe], cwd=tmp, check=True, timeout=15)

    def test_scanout_replacement_latch_evidence(self) -> None:
        """Verify real KMS pushbuffer-GET + Window ARMED ISO0 latch evidence (C37E..C77E & C97E+, wrap, lost GPU, stop)."""
        source = SOURCE.read_text()
        stopped_fn = function(source, "static bool kms_head_scanout_confirmed_stopped_locked(")
        pb_pos_fn = function(source, "static bool kms_pb_consumed_pos(")
        poll_win_fn = function(source, "static void kms_poll_win_latch_locked(")
        poll_cur_fn = function(source, "static void kms_poll_cur_latch_locked(")
        rec_win_fn = function(source, "static u64 kms_record_win_submit_locked(")
        rec_cur_fn = function(source, "static u64 kms_record_cur_submit_locked(")
        latched_fn = function(source, "static bool kms_scanout_replacement_latched(")

        harness = f"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define __iomem
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_UDISP_CHANNEL_STRIDE 0x00001000U
#define NVDISP_WIN_ARMED_BAR0_BASE 0x00010800U
#define NVDISP_PB_RING_BYTES 0x00001000U
#define NVDISP_WIN_SET_CTX_DMA_ISO0 0x0240U
#define NVDISP_WIN_SET_OFFSET_ISO0  0x0260U
#define NVDISP_WIN_SET_SURF_HI_ISO0 0x0658U
#define NVDISP_WIN_SET_SURF_LO_ISO0 0x0670U
#define NV_RS_KMS_LATCH_RING 16U

static u8 bar0_mem[0x20000];
static u32 readl(const void __iomem *p) {{
    u32 v;
    memcpy(&v, p, sizeof(v));
    return v;
}}
static void bar0_w32(u32 off, u32 v) {{
    memcpy(bar0_mem + off, &v, sizeof(v));
}}
static void mutex_lock(int *m) {{ assert(*m == 0); (*m)++; }}
static void mutex_unlock(int *m) {{ assert(*m == 1); (*m)--; }}

struct nv_rs_kms_win_submit {{
    u64 seq;
    u64 pb_pos;
    u32 iso0_hi;
    u32 iso0_lo;
}};
struct nv_rs_kms_cur_submit {{
    u64 seq;
    u64 pb_pos;
}};
struct nv_rs_kms_head_state {{
    bool hw_active, hw_scanout_armed, hw_detach_pending, hw_win_blanked;
    u32 hw_win_iso0_hi, hw_win_iso0_lo;
    u64 win_submit_seq, win_latched_seq;
    struct nv_rs_kms_win_submit win_submits[NV_RS_KMS_LATCH_RING];
    u64 cur_submit_seq, cur_latched_seq;
    struct nv_rs_kms_cur_submit cur_submits[NV_RS_KMS_LATCH_RING];
}};
struct nv_rs_kms_device {{
    u32 num_heads;
    bool has_physical_connectors, hw_channels_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct {{ u32 window_channel_class; }} caps;
    void __iomem *disp_bar0;
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    u64 core_pb_lap, win_pb_lap[NV_RS_KMS_MAX_HEADS];
    int commit_lock;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
}};

{stopped_fn}
{pb_pos_fn}
{poll_win_fn}
{poll_cur_fn}
{rec_win_fn}
{rec_cur_fn}
{latched_fn}

int main(void) {{
    struct nv_rs_kms_device dev;
    u64 seq1, seq2, seq3, cseq1;
    const u32 win_ctrl_off = 0x10000U;
    const u32 win_armed_off = NVDISP_WIN_ARMED_BAR0_BASE;

    /* 1. Turing/Ampere/Ada (C57E): CTX_DMA_ISO0 + OFFSET_ISO0 */
    memset(&dev, 0, sizeof(dev));
    memset(bar0_mem, 0, sizeof(bar0_mem));
    dev.num_heads = 1U;
    dev.has_physical_connectors = true;
    dev.hw_channels_ready = true;
    dev.win_ready[0] = true;
    dev.caps.window_channel_class = 0xc57eU;
    dev.disp_bar0 = bar0_mem;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_scanout_armed = true;

    /* Submit FB1 at win_put=0x100; latch it. */
    dev.win_put[0] = 0x100U;
    dev.heads[0].hw_win_iso0_hi = 0xc1d00001U;
    dev.heads[0].hw_win_iso0_lo = 0x10U;
    seq1 = kms_record_win_submit_locked(&dev, 0U);
    bar0_w32(win_ctrl_off + 4U, 0x100U);
    bar0_w32(win_armed_off + NVDISP_WIN_SET_CTX_DMA_ISO0, 0xc1d00001U);
    bar0_w32(win_armed_off + NVDISP_WIN_SET_OFFSET_ISO0, 0x10U);
    assert(kms_scanout_replacement_latched(&dev, 0U, 0U, seq1));

    /* Submit FB2 at win_put=0x200; stall in pushbuffer (GET=0x100 < 0x200): MUST return false! */
    dev.win_put[0] = 0x200U;
    dev.heads[0].hw_win_iso0_hi = 0xc1d00002U;
    dev.heads[0].hw_win_iso0_lo = 0x20U;
    seq2 = kms_record_win_submit_locked(&dev, 0U);
    assert(!kms_scanout_replacement_latched(&dev, 0U, 0U, seq2));

    /* Window FE consumes into ASSY (GET=0x200 == PUT), BUT ARMED still shows FB1: MUST STILL return false! */
    bar0_w32(win_ctrl_off + 4U, 0x200U);
    assert(!kms_scanout_replacement_latched(&dev, 0U, 0U, seq2));

    /* Even if ARMED somehow showed FB2 while GET=0x100 < 0x200: MUST return false! */
    bar0_w32(win_ctrl_off + 4U, 0x100U);
    bar0_w32(win_armed_off + NVDISP_WIN_SET_CTX_DMA_ISO0, 0xc1d00002U);
    bar0_w32(win_armed_off + NVDISP_WIN_SET_OFFSET_ISO0, 0x20U);
    assert(!kms_scanout_replacement_latched(&dev, 0U, 0U, seq2));

    /* Both GET=0x200 AND ARMED==FB2: NOW confirmed latched! */
    bar0_w32(win_ctrl_off + 4U, 0x200U);
    assert(kms_scanout_replacement_latched(&dev, 0U, 0U, seq2));

    /* 2. Ring wrap: lap advances 0 -> 1, win_put=0x80 while GET still on lap 0 at 0xf00 (> cur_put). */
    dev.win_pb_lap[0] = 1ULL;
    dev.win_put[0] = 0x80U;
    dev.heads[0].hw_win_iso0_hi = 0xc1d00003U;
    dev.heads[0].hw_win_iso0_lo = 0x30U;
    seq3 = kms_record_win_submit_locked(&dev, 0U);
    bar0_w32(win_ctrl_off + 4U, 0xf00U);
    bar0_w32(win_armed_off + NVDISP_WIN_SET_CTX_DMA_ISO0, 0xc1d00003U);
    bar0_w32(win_armed_off + NVDISP_WIN_SET_OFFSET_ISO0, 0x30U);
    assert(!kms_scanout_replacement_latched(&dev, 0U, 0U, seq3));
    /* GET wraps onto lap 1 at 0x80: NOW seq3 confirms! */
    bar0_w32(win_ctrl_off + 4U, 0x80U);
    assert(kms_scanout_replacement_latched(&dev, 0U, 0U, seq3));

    /* 3. Blackwell C97E+: SURF_HI_ISO0 / SURF_LO_ISO0 + lost GPU (0xffffffff) fails closed. */
    dev.caps.window_channel_class = 0xc97eU;
    dev.win_put[0] = 0x180U;
    dev.heads[0].hw_win_iso0_hi = 0x1U;
    dev.heads[0].hw_win_iso0_lo = 0x40000005U;
    seq3 = kms_record_win_submit_locked(&dev, 0U);
    bar0_w32(win_ctrl_off + 4U, 0x180U);
    bar0_w32(win_armed_off + NVDISP_WIN_SET_SURF_HI_ISO0, 0xffffffffU);
    bar0_w32(win_armed_off + NVDISP_WIN_SET_SURF_LO_ISO0, 0xffffffffU);
    assert(!kms_scanout_replacement_latched(&dev, 0U, 0U, seq3));
    bar0_w32(win_armed_off + NVDISP_WIN_SET_SURF_HI_ISO0, 0x1U);
    bar0_w32(win_armed_off + NVDISP_WIN_SET_SURF_LO_ISO0, 0x40000005U);
    assert(kms_scanout_replacement_latched(&dev, 0U, 0U, seq3));

    /* 4. Core cursor channel: stalled Core GET < core_put returns false; confirmed stop returns true. */
    dev.core_put = 0x140U;
    cseq1 = kms_record_cur_submit_locked(&dev, 0U);
    bar0_w32(4U, 0x100U);
    assert(!kms_scanout_replacement_latched(&dev, 0U, 1U, cseq1));
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_scanout_armed = false;
    dev.heads[0].hw_detach_pending = false;
    assert(kms_scanout_replacement_latched(&dev, 0U, 1U, cseq1));
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "scanout_latch_probe"
            subprocess.run(["cc", "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input=harness, text=True, check=True)
            subprocess.run([probe], cwd=tmp, check=True, timeout=15)
