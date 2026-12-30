#!/usr/bin/env python3
"""Compiled-C checks for per-submission Kepler B1 apply confirmation (PR #1951 task 04)."""

from pathlib import Path
import os
import shlex
import subprocess
import tempfile
import unittest

MODESET = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
DRM = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"


def extract_function(source: str, signature: str) -> str:
    start = source.index(signature)
    open_brace = source.index("{", start)
    depth = 0
    for i in range(open_brace, len(source)):
        if source[i] == "{":
            depth += 1
        elif source[i] == "}":
            depth -= 1
            if depth == 0:
                return source[start:i + 2]
    raise AssertionError(signature)


def cc_cmd():
    return shlex.split(os.environ.get("CC", "cc")) or ["cc"]


HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef char __iomem;
#define EBUSY 16
#define NV_KEP_CH_CTRL 0x0010490U
#define NV_KEP_CH_USER 0x00040000U
#define NV_KEP_CORE_HEAD_BASE(head) (0x400U + (head) * 0x300U)
#define NV_KEP_HEAD_OR 0x004U
#define NV_KEP_HEAD_CONTROL 0x008U
#define NV_KEP_HEAD_CTX_DMAS 0x074U
#define NV_KEP_BASE_SURF_OFFSET0 0x400U
#define NV_KEP_BASE_SURF_OFFSET1 0x404U
#define NV_KEP_BASE_SURF_SIZE 0x408U
#define NV_KEP_BASE_SURF_STORAGE 0x40cU
#define NV_KEP_BASE_SURF_PARAMS 0x410U
#define NV_KEP_BASE_CTX_DMAS 0x0c0U
#define NV_KEP_RGPOS_V(head) (0x00016340U + (head) * 0x800U)
#define NV_KEP_RGPOS_H(head) (0x00016344U + (head) * 0x800U)
#define NV_KEP_CORE_NOTIFIER_DONE 0x00000001U
#define NV_KEP_SYNC_SLOT_STRIDE 0x00000080U
#define NV_KEP_SYNC_SLOTS 32U

struct nv_rs_kms_mem_entry;
struct nv_rs_kms_device {
    __iomem *kep_bar0;
    __iomem *kep_sync_va;
    u32 kep_sync_busy;
    bool kep_head_submitted[4];
    bool kep_head_done[4];
    bool kep_head_logged[4];
    bool kep_head_disable_pending[4];
    u32 kep_head_disable_sync_off[4];
    struct nv_rs_kms_mem_entry *kep_active_primary[4];
    struct nv_rs_kms_mem_entry *kep_active_cursor[4];
    bool kep_b1_mode_valid;
    bool kep_b1_commit_valid;
    u32 kep_core_put;
    u32 kep_base_put[4];
};

static void kms_kepler_clear_hw_ref(struct nv_rs_kms_mem_entry *entry)
{
    (void)entry;
}

static char bar[0x100000];
static char syncbar[0x1000];
static unsigned int sleeps;
static bool kep_super_ack = false;
static bool kep_super_service(struct nv_rs_kms_device *d) { (void)d; return false; }
#define usleep_range(a, b) (sleeps++)
#define pr_info(...) ((void)0)
#define pr_warn(...) do { if (0) printf(__VA_ARGS__); } while (0)
static u32 readl(const __iomem *p) { return *(const u32 *)p; }
static void writel(u32 v, __iomem *p) { *(u32 *)p = v; }
#define dma_wmb() __asm__ volatile("" ::: "memory")

__include_prepare__
__include_release__
__include_done__
__include_applied__
__include_wait__
__include_detach_applied__
__include_finish_pending__

static struct nv_rs_kms_device dev;

static void set_applied(u32 head, u32 or_val, u32 ctrl, u32 off, u32 size,
                        u32 storage, u32 param)
{
    u32 hm = NV_KEP_CH_USER + NV_KEP_CORE_HEAD_BASE(head);
    u32 bm = NV_KEP_CH_USER + 0x1000U;

    writel(or_val, dev.kep_bar0 + hm + NV_KEP_HEAD_OR);
    writel(ctrl, dev.kep_bar0 + hm + NV_KEP_HEAD_CONTROL);
    writel(off, dev.kep_bar0 + bm + NV_KEP_BASE_SURF_OFFSET0);
    writel(0, dev.kep_bar0 + bm + NV_KEP_BASE_SURF_OFFSET1);
    writel(size, dev.kep_bar0 + bm + NV_KEP_BASE_SURF_SIZE);
    writel(storage, dev.kep_bar0 + bm + NV_KEP_BASE_SURF_STORAGE);
    writel(param, dev.kep_bar0 + bm + NV_KEP_BASE_SURF_PARAMS);
}

int main(void)
{
    u32 off0 = 0, off1 = 0;
    const u32 or_val = 0x150U, ctrl = 0x31ec6000U;
    const u32 surf_off = 0x1010U, surf_size = 0x05a005a0U;
    const u32 storage = 0x01000400U, param = 0xcf00U;
    u32 hm = NV_KEP_CH_USER + NV_KEP_CORE_HEAD_BASE(0);
    u32 bm = NV_KEP_CH_USER + 0x1000U;

    dev.kep_bar0 = (__iomem *)bar;
    dev.kep_sync_va = (__iomem *)syncbar;

    /* Same-mode/same-surface replacement: the arm words can remain equal, so
     * only the fresh per-submission completion slot can prove this UPDATE. */
    set_applied(0, or_val, ctrl, surf_off, surf_size, storage, param);
    assert(kep_b1_sync_prepare(&dev, &off0) == 0);
    assert(off0 == 0U);
    writel(NV_KEP_CORE_NOTIFIER_DONE, dev.kep_sync_va + off0);
    assert(kep_b1_wait_apply(&dev, 0, or_val, ctrl, surf_off, surf_size,
                             storage, param, off0, "apply"));
    assert(dev.kep_sync_busy == 0U);

    /* A later submission gets a different slot. The old DONE word must not
     * acknowledge it even when every checked register already matches. Keep
     * slot 0 reserved so the allocator cannot reuse it. */
    dev.kep_sync_busy |= 1U;
    assert(kep_b1_sync_prepare(&dev, &off1) == 0);
    assert(off1 == NV_KEP_SYNC_SLOT_STRIDE);
    assert(!kep_b1_sync_done(&dev, off1));
    writel(NV_KEP_CORE_NOTIFIER_DONE, dev.kep_sync_va + off1);
    assert(kep_b1_wait_apply(&dev, 0, or_val, ctrl, surf_off, surf_size,
                             storage, param, off1, "apply"));
    assert((dev.kep_sync_busy & 1U) != 0U);

    /* A timed-out apply keeps its slot busy and leaves submitted=true,
     * done=false, so the next enable is refused until a confirmed disable. */
    dev.kep_head_submitted[0] = true;
    dev.kep_head_done[0] = false;
    dev.kep_sync_busy = 0U;
    assert(kep_b1_sync_prepare(&dev, &off0) == 0);
    sleeps = 0;
    assert(!kep_b1_wait_apply(&dev, 0, or_val, ctrl, surf_off, surf_size,
                              storage, param, off0, "apply"));
    assert(sleeps == 1000U);
    assert(dev.kep_sync_busy != 0U);
    /* With every slot reserved, no further submission can be armed. */
    dev.kep_sync_busy = 0xffffffffU;
    assert(kep_b1_sync_prepare(&dev, &off1) == -EBUSY);
    assert(dev.kep_head_submitted[0] && !dev.kep_head_done[0]);

    /* Pending disable retry: unconfirmed against the completion notifier or
     * either context DMA stays pending and untouched; detach confirmation
     * adopts it and clears stale submission/sync state. */
    dev.kep_head_submitted[0] = true;
    dev.kep_head_done[0] = false;
    dev.kep_head_logged[0] = true;
    dev.kep_head_disable_pending[0] = true;
    dev.kep_head_disable_sync_off[0] = NV_KEP_SYNC_SLOT_STRIDE;
    dev.kep_sync_busy = 0x5U;
    writel(0U, dev.kep_sync_va + NV_KEP_SYNC_SLOT_STRIDE);
    writel(1U, dev.kep_bar0 + hm + NV_KEP_HEAD_CTX_DMAS);
    writel(0U, dev.kep_bar0 + bm + NV_KEP_BASE_CTX_DMAS);
    assert(!kep_b1_finish_pending_disable(&dev, 0));
    assert(dev.kep_head_disable_pending[0]);
    assert(dev.kep_sync_busy == 0x5U);

    writel(NV_KEP_CORE_NOTIFIER_DONE, dev.kep_sync_va + NV_KEP_SYNC_SLOT_STRIDE);
    assert(!kep_b1_finish_pending_disable(&dev, 0));
    assert(dev.kep_head_disable_pending[0]);

    writel(0U, dev.kep_bar0 + hm + NV_KEP_HEAD_CTX_DMAS);
    writel(1U, dev.kep_bar0 + bm + NV_KEP_BASE_CTX_DMAS);
    assert(!kep_b1_finish_pending_disable(&dev, 0));
    assert(dev.kep_head_submitted[0] && !dev.kep_head_done[0]);
    assert(dev.kep_head_logged[0]);
    assert(dev.kep_head_disable_sync_off[0] == NV_KEP_SYNC_SLOT_STRIDE);

    writel(0U, dev.kep_bar0 + bm + NV_KEP_BASE_CTX_DMAS);
    assert(kep_b1_finish_pending_disable(&dev, 0));
    assert(!dev.kep_head_disable_pending[0]);
    assert(dev.kep_head_disable_sync_off[0] == 0U);
    assert(!dev.kep_head_submitted[0] && !dev.kep_head_done[0] &&
           !dev.kep_head_logged[0]);
    assert(dev.kep_sync_busy == 0U);
    assert(!kep_b1_finish_pending_disable(&dev, 0));

    puts("ok");
    return 0;
}
"""


class TestB1ApplyConfirmation(unittest.TestCase):
    def test_per_submission_notifier(self):
        source = MODESET.read_text()
        parts = [
            extract_function(source, "static int kep_b1_sync_prepare("),
            extract_function(source, "static void kep_b1_sync_release("),
            extract_function(source, "static bool kep_b1_sync_done("),
            extract_function(source, "static bool kep_b1_head_applied("),
            extract_function(source, "static bool kep_b1_wait_apply("),
            extract_function(source, "static bool kep_b1_detach_applied("),
            extract_function(source, "static bool kep_b1_finish_pending_disable("),
        ]
        code = HARNESS
        for token, part in zip([
            "__include_prepare__", "__include_release__", "__include_done__",
            "__include_applied__", "__include_wait__",
            "__include_detach_applied__", "__include_finish_pending__",
        ], parts):
            code = code.replace(token, part)
        with tempfile.TemporaryDirectory() as d:
            cfile = Path(d) / "test.c"
            cfile.write_text(code)
            exe = Path(d) / "test"
            subprocess.run(cc_cmd() + ["-Wall", "-Werror", "-O0", "-o", str(exe), str(cfile)], check=True)
            out = subprocess.run([str(exe)], check=True, capture_output=True, text=True)
            self.assertEqual(out.stdout.strip(), "ok")

    def test_drm_retains_failed_commit_framebuffers(self):
        source = DRM.read_text()
        self.assertIn("nv_rs_drm_retained_planes(nv_dev, nv_crtc, ps, cs, false)", source)
        self.assertIn("nv_rs_drm_retained_planes(nv_dev, nv_crtc, NULL, NULL, true)", source)
        # The old plane state is retired only after the commit path reports
        # success; failure paths retain both the old and new framebuffer.
        self.assertRegex(source, r"retained_planes\([^;]*false\)[\s\S]*retained_planes\([^;]*true\)")


if __name__ == "__main__":
    unittest.main()
