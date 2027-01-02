"""Order of the display channel setup in the real kms_init_rm_display_session() (issue #2048).

Stock allocates the core channel, then the window channels, then the cursors, and leaves the firmware's scanout
alone until the first modeset (nvAllocCoreChannelEvo and EvoInitChannelC5, open-gpu-kernel-modules 580.178.04).
"""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def extract(source: str, start: str, end: str = "}") -> str:
    match = re.search(rf"(?ms)^{re.escape(start)}[^;]*?\{{.*?^{re.escape(end)}$", source)
    if match is None:
        raise AssertionError(f"not found: {start}")
    return match.group(0)


HEAD = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t ktime_t;
#define __iomem
#define PAGE_SIZE 4096U
#define NV_RS_KMS_MAX_HEADS 4U
#define ktime_get() ((ktime_t)0)
#define ktime_sub(a, b) ((a) - (b))
#define ktime_to_ms(t) ((long long)(t))
#define pr_info(...) ((void)snprintf(log_line, sizeof(log_line), __VA_ARGS__))
#define pr_warn pr_info
#define kms_fail(rc, ...) ((void)(rc), pr_info(__VA_ARGS__))
static char log_line[512];
struct nv_rs_modeset_dma_buf { void *cpu_va; u64 dma_addr; u64 size; };
struct nv_rs_kms_device {
    u32 gpu_id, h_client, num_heads, boot_display_mask, core_put;
    struct {
        u32 core_channel_class, window_channel_class, cursor_channel_class;
        u32 display_present, disp_class, sf_user_class, max_heads;
    } caps;
    u8 *disp_bar0;
    struct nv_rs_modeset_dma_buf notify_pb, core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    bool notify_ready, core_ch_ready, hw_channels_ready, rm_disp_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    struct {
        struct nv_rs_modeset_dma_buf crc_notifier_buf;
        u32 crc_notifier_ctxdma;
        bool crc_notifier_ready;
    } heads[NV_RS_KMS_MAX_HEADS];
};
"""

MOCKS = r"""
enum event { ALLOC, BIND, PUSH, KICK, IDLE };
static struct { enum event what; u32 id, value; const void *pb; } trace[256]; /* pb: PUSH only */
static u32 trace_n, bind_st;
static bool idle_ok;
static u8 page[PAGE_SIZE], bar0[0x20000];

static void note(enum event what, u32 id, u32 value)
{
    assert(trace_n < 256U);
    trace[trace_n].what = what;
    trace[trace_n].id = id;
    trace[trace_n].pb = NULL;
    trace[trace_n++].value = value;
}
static u32 readl(const u8 *p) { u32 v; memcpy(&v, p, sizeof(v)); return v; }
static u32 kms_find_device_instance(u32 g) { (void)g; return 0; }
static void kms_restore_disp_instmem(struct nv_rs_kms_device *d) { (void)d; }
static u32 kms_rm_alloc_root(u32 *c) { *c = 0xc1d00000U; return 0; }
static int kms_resolve_rm_device_instance(u32 c, u32 g, u32 *i, u32 *s) { (void)c; (void)g; *i = *s = 0; return 0; }
static bool kms_rm_free_confirmed(u32 c, u32 p, u32 h) { (void)c; (void)p; (void)h; return true; }
static u32 kms_rm_alloc(u32 c, u32 p, u32 h, u32 cls, void *a)
{
    (void)c; (void)p; (void)a;
    note(ALLOC, h, cls);
    return 0;
}
static u32 kms_rm_alloc_sized(u32 c, u32 p, u32 h, u32 cls, void *a, u32 n) { (void)n; return kms_rm_alloc(c, p, h, cls, a); }
static void kms_register_hotplug_event(u32 c) { (void)c; }
static u32 kms_rm_control(u32 c, u32 o, u32 cmd, void *p, u32 n)
{
    (void)c; (void)o; (void)n;
    assert(cmd == NV0073_CMD_SYSTEM_GET_NUM_HEADS);
    ((struct nv0073_get_num_heads_params *)p)->num_heads = NV_RS_KMS_MAX_HEADS;
    return 0;
}
static u32 kms_get_boot_displays(u32 c) { (void)c; return 0; }
static int nv_rs_modeset_dma_alloc(u32 g, size_t n, struct nv_rs_modeset_dma_buf *b)
{
    (void)g;
    assert(n <= sizeof(page));
    b->cpu_va = page;
    b->dma_addr = 0x100000U;
    b->size = n;
    return 0;
}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) { memset(b, 0, sizeof(*b)); }
static u32 nv_rs_modeset_gsp_register_mem(u32 g, u32 c, u32 d, u32 m, u32 cls, u64 a, u64 s, u32 k, u32 f)
{ (void)g; (void)c; (void)d; (void)m; (void)cls; (void)a; (void)s; (void)k; (void)f; return 0; }
static u32 nv_rs_modeset_gsp_alloc_ctxdma(u32 g, u32 c, u32 d, u32 sd, u32 x, u32 m, u32 f, u64 o, u64 l)
{ (void)g; (void)c; (void)d; (void)sd; (void)x; (void)m; (void)f; (void)o; (void)l; return 0; }
static u32 nv_rs_modeset_gsp_bind_ctxdma(u32 g, u32 c, u32 ch, u32 ctx)
{
    (void)g; (void)c;
    note(BIND, ctx, ch);
    return ctx == NV_KMS_H_SYNC_PB_CTX ? bind_st : 0;
}
static bool nvdisp_pb_make_room(void *c, void *pb, u32 *put, u32 n) { (void)c; (void)pb; (void)put; (void)n; return true; }
static void nvdisp_pb_push1(void *pb, u32 *put, u32 m, u32 v)
{
    *put += 8U;
    note(PUSH, m, v);
    trace[trace_n - 1U].pb = pb;
}
static void nvdisp_pb_kickoff(void *ch, u32 put) { note(KICK, (u32)((u8 *)ch - bar0), put); }
static bool nvdisp_pb_wait_idle(void *ch, u32 put) { note(IDLE, (u32)((u8 *)ch - bar0), put); return idle_ok; }
static void ca_capture_boot_route(struct nv_rs_kms_device *d, u32 n) { (void)d; (void)n; }
"""

MAIN = r"""
static struct nv_rs_kms_device dev;

static void run(u32 core)
{
    memset(&dev, 0, sizeof(dev));
    trace_n = 0;
    dev.gpu_id = 0x2d00U;
    dev.disp_bar0 = bar0;
    dev.caps.core_channel_class = core;
    dev.caps.window_channel_class = core + 1U;
    dev.caps.cursor_channel_class = core - 3U;
    dev.caps.display_present = 1U;
    kms_init_rm_display_session(&dev);
}
static int find(enum event what, u32 id)
{
    for (u32 i = 0; i < trace_n; i++)
        if (trace[i].what == what && trace[i].id == id)
            return (int)i;
    return -1;
}
/* Methods that latch state or take a head, window or SOR from the firmware. */
static bool touches_scanout(u32 m)
{
    if (m == NVDISP_CORE_UPDATE)
        return true;
    for (u32 i = 0; i < 8U; i++)
        if (m == NVDISP_CORE_WIN_SET_CTRL_BASE + i * 0x80U || m == NVDISP_CORE_SOR_SET_CTRL_BASE + i * 0x20U ||
            m == nvdisp_head_base(&dev, i) + NVDISP_HEAD_SET_DISPLAY_ID0)
            return true;
    return false;
}
static void check_no_window_or_cursor(void)
{
    assert(dev.core_ch_ready && !dev.hw_channels_ready);
    for (u32 h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
        assert(!dev.win_ready[h] && !dev.cursor_ready[h]);
        assert(find(ALLOC, NV_KMS_H_WIN_CH_BASE + h) < 0 && find(ALLOC, NV_KMS_H_CURSOR_CH_BASE + h) < 0);
    }
}
static void check_order(u32 core)
{
    int core_ch, kick, idle, last_push = -1;

    run(core);
    core_ch = find(ALLOC, NV_KMS_H_CORE_CH);
    kick = find(KICK, 0);
    idle = find(IDLE, 0);
    for (u32 i = 0; i < trace_n; i++)
        if (trace[i].what == PUSH) {
            assert(trace[i].pb == &dev.core_pb && !touches_scanout(trace[i].id));
            last_push = (int)i;
        }

    /* The core has consumed all of its init methods before any window channel exists (below). */
    assert(core_ch >= 0 && core_ch < last_push && last_push < kick && kick < idle);
    assert(trace[kick].value == dev.core_put && trace[idle].value == dev.core_put);
    if (nvdisp_core_is_c9_plus(&dev)) {
        assert(find(PUSH, NVDISP_CORE_SET_NOTIFIER_ADDR_LO) > core_ch);
    } else {
        int bind = find(BIND, NV_KMS_H_SYNC_PB_CTX);

        assert(core_ch < bind && bind < find(PUSH, NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER));
        assert(trace[bind].value == NV_KMS_H_CORE_CH);
    }
    for (u32 w = 0; w < 8U; w++)
        assert(find(PUSH, NVDISP_CORE_WIN_SET_CTRL_BASE + w * 0x80U + NVDISP_CORE_WIN_USAGE_BOUNDS_OFF) > core_ch);
    for (u32 h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
        int win = find(ALLOC, NV_KMS_H_WIN_CH_BASE + h);

        /* idle >= 0, so a missing window or cursor allocation (-1) fails too */
        assert(idle < win && win < find(ALLOC, NV_KMS_H_CURSOR_CH_BASE + h));
        assert(dev.win_ready[h] && dev.cursor_ready[h]);
    }
    assert(dev.hw_channels_ready);
}

int main(void)
{
    static const u32 cores[] = { 0xc37dU, 0xc57dU, 0xc67dU, 0xc77dU, 0xc97dU, 0xca7dU };
    const u32 inherited = 0x138U, past_limit = NVDISP_PB_PUT_LIMIT;

    /* Window 1 was left with a GET by its previous owner, window 2 with one past the wrap limit. */
    memcpy(bar0 + 0x10004U + NV_UDISP_CHANNEL_STRIDE, &inherited, sizeof(inherited));
    memcpy(bar0 + 0x10004U + 2U * NV_UDISP_CHANNEL_STRIDE, &past_limit, sizeof(past_limit));
    idle_ok = true;
    for (u32 i = 0; i < sizeof(cores) / sizeof(cores[0]); i++) {
        int wrap;

        check_order(cores[i]);
        assert(dev.win_put[0] == 0 && dev.win_put[1] == inherited && dev.win_put[2] == 0);
        wrap = find(KICK, 0x10000U + 2U * NV_UDISP_CHANNEL_STRIDE);
        assert(wrap > find(ALLOC, NV_KMS_H_WIN_CH_BASE + 2U) && trace[wrap].value == 0);
    }

    /* A core that does not consume its init methods gets no window or cursor channel. */
    idle_ok = false;
    run(0xc57dU);
    check_no_window_or_cursor();

    /* Without a bound notifier no method is sent at all. */
    idle_ok = true;
    bind_st = 0x1fU;
    run(0xc57dU);
    check_no_window_or_cursor();
    for (u32 i = 0; i < trace_n; i++)
        assert(trace[i].what != PUSH && trace[i].what != KICK);
    return 0;
}
"""


class ModesetCoreInitOrderTests(unittest.TestCase):
    def test_core_init_is_consumed_before_windows_and_leaves_scanout_alone(self) -> None:
        source = MODESET_C.read_text(encoding="utf-8")
        defines = re.findall(
            r"(?m)^#define (?:NV_KMS_H_|NVDISP_|NV_UDISP_|NV0073_CMD_SYSTEM_GET_NUM)\w+[ \t]+[^\n\\]*$",
            source,
        )
        parts = [
            HEAD,
            "\n".join(line.split("/*")[0] for line in defines),
            *(
                extract(source, f"struct {name} ", "};")
                for name in (
                    "nv0073_get_num_heads_params",
                    "nvdisp_dma_ch_alloc_params",
                    "nvdisp_pio_ch_alloc_params",
                )
            ),
            extract(source, "static inline bool nvdisp_core_is_c9_plus("),
            extract(source, "static inline u32 nvdisp_head_base("),
            MOCKS,
            # Only once the ctxdma setup is a helper of its own (#3864).
            *(extract(source, sig) for sig in ("static u32 kms_register_sysmem_ctxdma(",) if sig in source),
            extract(source, "static void kms_init_rm_display_session("),
            MAIN,
        ]
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "core_init_order"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-UNDEBUG", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join(parts),
                text=True,
                check=True,
            )
            run_probe(exe, "core_init_order", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
