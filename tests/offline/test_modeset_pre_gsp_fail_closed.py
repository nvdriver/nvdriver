"""Compiled-C regression tests for pre-GSP & core-init fail-closed display sessions (#2301).

Exercises the real `kms_init_rm_display_session()` extracted from
`kernel-open/nvidia-modeset/nvidia_rs_modeset.c` to verify:
1. Pre-GSP Pascal EVO (`display_present=1, is_gsp_rm=0, core=0x987d, win=0x927c`):
   when GSP memory registration returns `NV_ERR_NOT_SUPPORTED` (`0x56`),
   `notify_ready`, `core_ch_ready`, `hw_channels_ready`, and `rm_disp_ready`
   all remain `false`, and the logged session summary reports `rc=0x56` (not `0x0`).
2. GSP-RM display GPU (`display_present=1, is_gsp_rm=1, core=0xc67d, win=0xc67e`):
   when notifier/core pushbuf registration or Core channel alloc fails,
   `rm_disp_ready` remains `false` and the failing RM status is reported.
3. Headless compute GPU (`display_present=0, core=0xc37d, win=0xc37e`):
   still completes RM session setup (`rm_disp_ready=true, rc=0x0`).
4. Healthy GSP-RM display GPU (`display_present=1, is_gsp_rm=1, core=0xc67d, win=0xc67e`):
   completes notifier, Core, and all Window channels with `rm_disp_ready=true`,
   `core_ch_ready=true`, `hw_channels_ready=true`, `rc=0x0`.
"""

from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def extract_function(source: str, signature_prefix: str) -> str:
    pattern = re.compile(
        rf"(?m)^{re.escape(signature_prefix)}[^\n]*\n\{{[\s\S]*?\n\}}$"
    )
    match = pattern.search(source)
    if match is None:
        raise AssertionError(f"function not found: {signature_prefix}")
    return match.group(0)


HARNESS_PREFIX = r"""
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
#define NV_ERR_NO_MEMORY 0x00000051U
#define PAGE_SIZE 4096U
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
#define NVDISP_NOTIFIER_SIZE 4096U
#define NVDISP_PB_RING_BYTES 65536U
#define NVDISP_PB_PUT_LIMIT 65000U
#define NV_KMS_H_DEVICE 0x10U
#define NV_KMS_H_SUBDEVICE 0x11U
#define NV_KMS_H_DISP_COMMON 0x12U
#define NV_KMS_H_NVDISPLAY 0x13U
#define NV_KMS_H_SF_USER 0x14U
#define NV_KMS_H_SYNC_PB_MEM 0x20U
#define NV_KMS_H_SYNC_PB_CTX 0x21U
#define NV_KMS_H_CORE_PB_MEM 0x22U
#define NV_KMS_H_CORE_PB_CTX 0x23U
#define NV_KMS_H_CORE_CH 0x24U
#define NV_KMS_H_WIN_PB_MEM_BASE 0x30U
#define NV_KMS_H_WIN_PB_CTX_BASE 0x40U
#define NV_KMS_H_WIN_CH_BASE 0x50U
#define NV_KMS_H_CURSOR_CH_BASE 0x60U
#define NV_KMS_H_CRC_MEM_BASE 0x70U
#define NV_KMS_H_CRC_CTX_BASE 0x80U
#define NV0073_CMD_SYSTEM_GET_NUM_HEADS 0x730102U
#define NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER 0x208U
#define NVDISP_CORE_SET_NOTIFIER_ADDR_HI 0x20cU
#define NVDISP_CORE_SET_NOTIFIER_ADDR_LO 0x210U
#define NVDISP_C9_ADDR_APERTURE_SYSMEM_COH 0x2U
#define NVDISP_C9_ADDR_VALID 0x1U
#define NVDISP_CORE_WIN_SET_CTRL_BASE 0x2000U
#define NVDISP_CORE_WIN_FMT_BOUNDS_OFF 0x0U
#define NVDISP_CORE_WIN_ROTATED_FMT_BOUNDS_OFF 0x4U
#define NVDISP_CORE_WIN_USAGE_BOUNDS_OFF 0x8U

static char g_last_done_log[512];

#define pr_info(fmt, ...) do {                                                \
    char _buf[512];                                                           \
    snprintf(_buf, sizeof(_buf), fmt, ##__VA_ARGS__);                         \
    if (strstr(_buf, "display session init done:"))                           \
        snprintf(g_last_done_log, sizeof(g_last_done_log), "%s", _buf);       \
} while (0)
#define pr_warn(fmt, ...) ((void)0)

static ktime_t ktime_get(void) { return 0; }
static ktime_t ktime_sub(ktime_t a, ktime_t b) { return a - b; }
static long long ktime_to_ms(ktime_t t) { return (long long)t; }

struct nv_rs_modeset_dma_buf {
    void *cpu_va;
    u64 dma_addr;
    u64 size;
    void *os_handle;
};
struct nv_rs_kms_gpu_caps {
    u8 display_present;
    u8 is_gsp_rm;
    u8 max_heads;
    u32 disp_class;
    u32 sf_user_class;
    u32 core_channel_class;
    u32 window_channel_class;
    u32 cursor_channel_class;
};
struct nv_rs_kms_head_state {
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
    u32 crc_notifier_ctxdma;
    bool crc_notifier_ready;
};
struct nv_rs_kms_device {
    u32 gpu_id;
    u32 h_client;
    u32 num_heads;
    u32 boot_display_mask;
    u32 core_put;
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool notify_ready;
    bool core_ch_ready;
    bool hw_channels_ready;
    bool rm_disp_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    bool cursor_ready[NV_RS_KMS_MAX_HEADS];
    void __iomem *disp_bar0;
    struct nv_rs_kms_gpu_caps caps;
    struct nv_rs_modeset_dma_buf notify_pb;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
};

struct nv0073_get_num_heads_params { u32 subdevice_instance; u32 num_heads; };
struct nvdisp_dma_ch_alloc_params { u32 channel_instance; u32 h_object_buffer; u64 p_control; };
struct nvdisp_pio_ch_alloc_params { u32 channel_instance; };

static u8 g_fake_dma[4096];
static u32 g_fake_bar0[0x20000 / 4];
static u32 g_notify_reg_mem_rc = 0U;
static u32 g_core_reg_mem_rc = 0U;
static u32 g_alloc_ctx_rc = 0U;
static u32 g_bind_ctx_rc = 0U;
static u32 g_core_alloc_rc = 0U;
static u32 g_win_fail_head = 0xffffffffU;
static u32 g_win_alloc_rc = 0U;
static bool g_dma_alloc_fail_core = false;
static u32 g_boot_route_calls = 0U;

static u32 kms_find_device_instance(u32 gpu_id) { (void)gpu_id; return 0U; }
static u32 kms_rm_alloc_root(u32 *out) { *out = 0xc1d00000U; return 0U; }
static u32 kms_rm_alloc(u32 c, u32 p, u32 o, u32 cls, void *param) {
    (void)c; (void)p; (void)o; (void)cls; (void)param; return 0U;
}
static u32 kms_rm_alloc_sized(u32 c, u32 p, u32 o, u32 cls, void *param, u32 sz) {
    (void)c; (void)p; (void)cls; (void)param; (void)sz;
    if (o == NV_KMS_H_CORE_CH)
        return g_core_alloc_rc;
    if (g_win_fail_head < NV_RS_KMS_MAX_HEADS &&
        o == NV_KMS_H_WIN_CH_BASE + g_win_fail_head)
        return g_win_alloc_rc;
    return 0U;
}
static u32 kms_rm_control(u32 c, u32 o, u32 cmd, void *param, u32 sz) {
    (void)c; (void)o; (void)sz;
    if (cmd == NV0073_CMD_SYSTEM_GET_NUM_HEADS) {
        ((struct nv0073_get_num_heads_params *)param)->num_heads = 4U;
        return 0U;
    }
    return 0U;
}
static u32 kms_get_boot_displays(u32 h_client) { (void)h_client; return 0U; }
static int nv_rs_modeset_dma_alloc(u32 gpu_id, u64 size, struct nv_rs_modeset_dma_buf *buf) {
    (void)gpu_id;
    if (g_dma_alloc_fail_core && size == NVDISP_PB_RING_BYTES)
        return -12;
    buf->cpu_va = g_fake_dma;
    buf->dma_addr = 0x100000ULL;
    buf->size = size;
    buf->os_handle = g_fake_dma;
    return 0;
}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *buf) {
    memset(buf, 0, sizeof(*buf));
}
static u32 nv_rs_modeset_gsp_register_mem(u32 g, u32 c, u32 d, u32 m, u32 cls,
                                          u64 addr, u64 sz, u32 kind, u32 flags) {
    (void)g; (void)c; (void)d; (void)cls; (void)addr; (void)sz; (void)kind; (void)flags;
    if (m == NV_KMS_H_SYNC_PB_MEM)
        return g_notify_reg_mem_rc;
    return g_core_reg_mem_rc;
}
static u32 nv_rs_modeset_gsp_alloc_ctxdma(u32 g, u32 c, u32 d, u32 s, u32 ctx,
                                          u32 m, u32 flags, u64 off, u64 lim) {
    (void)g; (void)c; (void)d; (void)s; (void)ctx; (void)m; (void)flags; (void)off; (void)lim;
    return g_alloc_ctx_rc;
}
static u32 nv_rs_modeset_gsp_bind_ctxdma(u32 g, u32 c, u32 ch, u32 ctx) {
    (void)g; (void)c; (void)ch; (void)ctx; return g_bind_ctx_rc;
}
static bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *dev) {
    return dev->caps.core_channel_class >= 0xc97dU;
}
static bool nvdisp_pb_make_room(void __iomem *bar, struct nv_rs_modeset_dma_buf *pb,
                                u32 *put, u32 bytes) {
    (void)bar; (void)pb; (void)put; (void)bytes; return true;
}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 v) {
    (void)pb; (void)m; (void)v; *put += 8U;
}
static void nvdisp_pb_kickoff(void __iomem *bar, u32 put) { (void)bar; (void)put; }
static bool nvdisp_pb_wait_idle(void __iomem *bar, u32 put) { (void)bar; (void)put; return true; }
static u32 readl(const volatile void __iomem *addr) { (void)addr; return 0U; }
static void ca_capture_boot_route(struct nv_rs_kms_device *dev, u32 head_count) {
    (void)dev; (void)head_count; ++g_boot_route_calls;
}
static void kms_register_hotplug_event(u32 h_client) {
    (void)h_client;
}
"""

HARNESS_MAIN = r"""
int main(void) {
    struct nv_rs_kms_device dev;

    /* 1. Pre-GSP Pascal EVO (Quadro P4000, GP104, #2301): gsp_register_mem returns 0x56. */
    memset(&dev, 0, sizeof(dev));
    g_last_done_log[0] = '\0';
    g_notify_reg_mem_rc = 0x56U;
    g_core_reg_mem_rc = 0x56U;
    g_alloc_ctx_rc = 0U;
    g_core_alloc_rc = 0U;
    g_dma_alloc_fail_core = false;
    g_boot_route_calls = 0U;
    dev.gpu_id = 16896U;
    dev.disp_bar0 = g_fake_bar0;
    dev.caps.display_present = 1U;
    dev.caps.is_gsp_rm = 0U;
    dev.caps.max_heads = 4U;
    dev.caps.disp_class = 0x9870U;
    dev.caps.core_channel_class = 0x987dU;
    dev.caps.window_channel_class = 0x927cU;
    kms_init_rm_display_session(&dev);
    assert(!dev.notify_ready);
    assert(!dev.core_ch_ready);
    assert(!dev.hw_channels_ready);
    assert(!dev.rm_disp_ready);
    assert(g_boot_route_calls == 0U);
    assert(strstr(g_last_done_log, "rc=0x56") != NULL);
    assert(strstr(g_last_done_log, "rc=0x0") == NULL);

    /* 2. GSP-RM display GPU where Core channel RM alloc fails (0x65 NV_ERR_TIMEOUT). */
    memset(&dev, 0, sizeof(dev));
    g_last_done_log[0] = '\0';
    g_notify_reg_mem_rc = 0U;
    g_core_reg_mem_rc = 0U;
    g_alloc_ctx_rc = 0U;
    g_core_alloc_rc = 0x65U;
    g_dma_alloc_fail_core = false;
    dev.gpu_id = 0x100U;
    dev.disp_bar0 = g_fake_bar0;
    dev.caps.display_present = 1U;
    dev.caps.is_gsp_rm = 1U;
    dev.caps.max_heads = 4U;
    dev.caps.disp_class = 0xc670U;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.window_channel_class = 0xc67eU;
    kms_init_rm_display_session(&dev);
    assert(dev.notify_ready);
    assert(!dev.core_ch_ready);
    assert(!dev.hw_channels_ready);
    assert(!dev.rm_disp_ready);
    assert(strstr(g_last_done_log, "rc=0x65") != NULL);

    /* 3. GSP-RM display GPU where core_pb DMA allocation fails (-ENOMEM -> 0x51 NV_ERR_NO_MEMORY). */
    memset(&dev, 0, sizeof(dev));
    g_last_done_log[0] = '\0';
    g_notify_reg_mem_rc = 0U;
    g_core_reg_mem_rc = 0U;
    g_core_alloc_rc = 0U;
    g_dma_alloc_fail_core = true;
    dev.gpu_id = 0x100U;
    dev.disp_bar0 = g_fake_bar0;
    dev.caps.display_present = 1U;
    dev.caps.is_gsp_rm = 1U;
    dev.caps.max_heads = 4U;
    dev.caps.disp_class = 0xc670U;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.window_channel_class = 0xc67eU;
    kms_init_rm_display_session(&dev);
    assert(!dev.core_ch_ready);
    assert(!dev.hw_channels_ready);
    assert(!dev.rm_disp_ready);
    assert(strstr(g_last_done_log, "rc=0x51") != NULL);

    /* 4. Headless compute GPU (display_present=0, e.g. Tesla V100): keeps rm_disp_ready=true. */
    memset(&dev, 0, sizeof(dev));
    g_last_done_log[0] = '\0';
    g_notify_reg_mem_rc = 0x56U;
    g_core_reg_mem_rc = 0x56U;
    g_dma_alloc_fail_core = false;
    dev.gpu_id = 0xb300U;
    dev.caps.display_present = 0U;
    dev.caps.is_gsp_rm = 0U;
    dev.caps.max_heads = 4U;
    dev.caps.core_channel_class = 0xc37dU;
    dev.caps.window_channel_class = 0xc37eU;
    kms_init_rm_display_session(&dev);
    assert(dev.rm_disp_ready);
    assert(!dev.hw_channels_ready);
    assert(strstr(g_last_done_log, "rc=0x0") != NULL);

    /* 5. Healthy GSP-RM display GPU: full Core + 4 Windows succeed. */
    memset(&dev, 0, sizeof(dev));
    g_last_done_log[0] = '\0';
    g_notify_reg_mem_rc = 0U;
    g_core_reg_mem_rc = 0U;
    g_alloc_ctx_rc = 0U;
    g_core_alloc_rc = 0U;
    g_dma_alloc_fail_core = false;
    g_boot_route_calls = 0U;
    dev.gpu_id = 0x100U;
    dev.disp_bar0 = g_fake_bar0;
    dev.caps.display_present = 1U;
    dev.caps.is_gsp_rm = 1U;
    dev.caps.max_heads = 4U;
    dev.caps.disp_class = 0xc670U;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.window_channel_class = 0xc67eU;
    dev.caps.cursor_channel_class = 0xc67aU;
    kms_init_rm_display_session(&dev);
    assert(dev.notify_ready);
    assert(dev.core_ch_ready);
    assert(dev.hw_channels_ready);
    assert(dev.rm_disp_ready);
    assert(dev.win_ready[0] && dev.win_ready[1] && dev.win_ready[2] && dev.win_ready[3]);
    assert(g_boot_route_calls == 1U);
    assert(strstr(g_last_done_log, "rc=0x0") != NULL);

    /* 6. Notifier-only registration failure with successful Core channel alloc:
     * preserves core_ch_ready=true & rm_disp_ready=true for teardown while leaving
     * hw_channels_ready=false so kms_open_device() rolls back with -EIO. */
    memset(&dev, 0, sizeof(dev));
    g_last_done_log[0] = '\0';
    g_notify_reg_mem_rc = 0x56U;
    g_core_reg_mem_rc = 0U;
    g_alloc_ctx_rc = 0U;
    g_core_alloc_rc = 0U;
    g_dma_alloc_fail_core = false;
    g_boot_route_calls = 0U;
    dev.gpu_id = 0x100U;
    dev.disp_bar0 = g_fake_bar0;
    dev.caps.display_present = 1U;
    dev.caps.is_gsp_rm = 1U;
    dev.caps.max_heads = 4U;
    dev.caps.disp_class = 0xc670U;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.window_channel_class = 0xc67eU;
    kms_init_rm_display_session(&dev);
    assert(!dev.notify_ready);
    assert(dev.core_ch_ready);
    assert(!dev.hw_channels_ready);
    assert(dev.rm_disp_ready);
    assert(g_boot_route_calls == 0U);
    assert(strstr(g_last_done_log, "rc=0x56") != NULL);

    /* 7. Core notifier bind_ctxdma failure (0x56): retains RM bind status in summary rc. */
    memset(&dev, 0, sizeof(dev));
    g_last_done_log[0] = '\0';
    g_notify_reg_mem_rc = 0U;
    g_core_reg_mem_rc = 0U;
    g_alloc_ctx_rc = 0U;
    g_bind_ctx_rc = 0x56U;
    g_core_alloc_rc = 0U;
    g_win_fail_head = 0xffffffffU;
    g_dma_alloc_fail_core = false;
    g_boot_route_calls = 0U;
    dev.gpu_id = 0x100U;
    dev.disp_bar0 = g_fake_bar0;
    dev.caps.display_present = 1U;
    dev.caps.is_gsp_rm = 1U;
    dev.caps.max_heads = 4U;
    dev.caps.disp_class = 0xc670U;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.window_channel_class = 0xc67eU;
    kms_init_rm_display_session(&dev);
    assert(dev.notify_ready);
    assert(dev.core_ch_ready);
    assert(!dev.hw_channels_ready);
    assert(dev.rm_disp_ready);
    assert(strstr(g_last_done_log, "rc=0x56") != NULL);

    /* 8. Window 1 RM allocation failure (0x65): records failing status instead of rc=0x0. */
    memset(&dev, 0, sizeof(dev));
    g_last_done_log[0] = '\0';
    g_notify_reg_mem_rc = 0U;
    g_core_reg_mem_rc = 0U;
    g_alloc_ctx_rc = 0U;
    g_bind_ctx_rc = 0U;
    g_core_alloc_rc = 0U;
    g_win_fail_head = 1U;
    g_win_alloc_rc = 0x65U;
    g_dma_alloc_fail_core = false;
    g_boot_route_calls = 0U;
    dev.gpu_id = 0x100U;
    dev.disp_bar0 = g_fake_bar0;
    dev.caps.display_present = 1U;
    dev.caps.is_gsp_rm = 1U;
    dev.caps.max_heads = 4U;
    dev.caps.disp_class = 0xc670U;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.window_channel_class = 0xc67eU;
    kms_init_rm_display_session(&dev);
    assert(dev.notify_ready);
    assert(dev.core_ch_ready);
    assert(dev.hw_channels_ready);
    assert(dev.win_ready[0] && !dev.win_ready[1]);
    assert(g_boot_route_calls == 0U);
    assert(strstr(g_last_done_log, "rc=0x65") != NULL);
    g_win_fail_head = 0xffffffffU;

    return 0;
}
"""


class ModesetPreGspFailClosedTests(unittest.TestCase):
    def test_kms_init_rm_display_session_fail_closed(self) -> None:
        source = MODESET_C.read_text(encoding="utf-8")
        init_fn = extract_function(
            source, "static void kms_init_rm_display_session("
        )
        c_src = "\n".join((HARNESS_PREFIX, init_fn, HARNESS_MAIN))
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "test_pre_gsp_fail_closed"
            subprocess.run(
                ["cc", "-O2", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=c_src,
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)


if __name__ == "__main__":
    unittest.main()
