#!/usr/bin/env python3
"""Compiled-C checks for Kepler B1 output gamma LUT preparation."""

from pathlib import Path
import re
import shlex
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MODESET = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def extract_function(source: str, signature: str) -> str:
    start = source.find(signature)
    while start != -1:
        open_brace = source.find("{", start)
        close_paren = source.find(")", start)
        if close_paren != -1 and source[close_paren + 1 : open_brace].strip() == "":
            depth = 0
            for i in range(open_brace, len(source)):
                if source[i] == "{":
                    depth += 1
                elif source[i] == "}":
                    depth -= 1
                    if depth == 0:
                        return source[start : i + 2]
            raise AssertionError(signature)
        start = source.find(signature, start + 1)
    raise AssertionError(signature)


def cc_cmd():
    return shlex.split(__import__("os").environ.get("CC", "cc")) or ["cc"]


HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <errno.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define pr_info(fmt, ...) ((void)0)
#define wmb() __asm__ volatile("" ::: "memory")
#define NV_KEP_HANDLE_VRAM 0xf0000001U

struct nv_rs_kms_color_lut {
    u16 red, green, blue, reserved;
};

struct nv_rs_kms_device {
    void *kep_lut_va;
    u64 kep_lut_vram;
    bool kep_lut_ready;
    bool kep_lut_loaded;
    bool kep_lut_active;
    u8 kep_lut_buffer;
    u8 kep_lut_active_buffer;
    bool kep_lut_pending;
    const void *kep_lut_cur;
    u32 kep_lut_size;
    u32 kep_lut_lo;
    u32 kep_lut_origin;
};

static void writew(u16 v, void *p) { memcpy(p, &v, sizeof(v)); }

__include_constants__
__include_extract__
__include_prepare__
__include_commit__

static u8 va[NV_KEP_LUT_TOTAL_BYTES];

static u16 rd16(const u8 *p)
{
    u16 v;
    memcpy(&v, p, sizeof(v));
    return v;
}

int main(void)
{
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_color_lut lut[1024];
    u32 i;

    memset(&dev, 0, sizeof(dev));
    memset(va, 0, sizeof(va));
    dev.kep_lut_va = va;
    dev.kep_lut_vram = 0x00400000ULL;
    dev.kep_lut_ready = true;

    for (i = 0; i < 1024U; i++) {
        lut[i].red = (u16)(i * 64U);
        lut[i].green = (u16)(65535U - i * 64U);
        lut[i].blue = (u16)(i == 0U ? 0U : (i == 1023U ? 65535U : i * 48U));
        lut[i].reserved = 0x1234U;
    }

    assert(kep_lut_extract14(0U) == 0U);
    assert(kep_lut_extract14(0x8000U) == 0x2000U);
    assert(kep_lut_extract14(0xffffU) == 0x3ff8U);

    /* First 256-entry table: buffer 0 -> 1, 257-entry interpolate mode. */
    assert(kms_kepler_lut_prepare(&dev, lut, 256U, true) == 0);
    assert(dev.kep_lut_active && dev.kep_lut_loaded && dev.kep_lut_size == 256U);
    assert(dev.kep_lut_buffer == 1U);
    assert(dev.kep_lut_active_buffer == 0U);
    assert(dev.kep_lut_pending);
    assert(dev.kep_lut_origin == (u32)((0x00400000ULL + NV_KEP_LUT_BUFFER_STRIDE) >> 8));
    assert(dev.kep_lut_lo == (NV_KEP_LUT_LO_ENABLE | NV_KEP_LUT_MODE_257));
    assert(rd16(&va[NV_KEP_LUT_BUFFER_STRIDE + 0U]) == 0x6000U + kep_lut_extract14(lut[0].red));
    assert(rd16(&va[NV_KEP_LUT_BUFFER_STRIDE + 2U]) == 0x6000U + kep_lut_extract14(lut[0].green));
    assert(rd16(&va[NV_KEP_LUT_BUFFER_STRIDE + 4U]) == 0x6000U + kep_lut_extract14(lut[0].blue));
    assert(rd16(&va[NV_KEP_LUT_BUFFER_STRIDE + 255U * 8U + 0U]) ==
           0x6000U + kep_lut_extract14(lut[255U].red));
    /* Interpolation reads one past the table: last content entry is replicated. */
    assert(rd16(&va[NV_KEP_LUT_BUFFER_STRIDE + 256U * 8U + 0U]) ==
           0x6000U + kep_lut_extract14(lut[255U].red));
    assert(rd16(&va[NV_KEP_LUT_BUFFER_STRIDE + 256U * 8U + 2U]) ==
           0x6000U + kep_lut_extract14(lut[255U].green));
    assert(rd16(&va[NV_KEP_LUT_BUFFER_STRIDE + 256U * 8U + 4U]) ==
           0x6000U + kep_lut_extract14(lut[255U].blue));

    /* Same pointer/size with no changed flag reuses the programmed buffer. */
    memset(va + NV_KEP_LUT_BUFFER_STRIDE, 0xaa, NV_KEP_LUT_BUFFER_STRIDE);
    assert(kms_kepler_lut_prepare(&dev, lut, 256U, false) == 0);
    assert(dev.kep_lut_buffer == 1U);
    assert(va[NV_KEP_LUT_BUFFER_STRIDE] == 0xaaU);

    /* A confirmed submission makes buffer 1 the active table. */
    kms_kepler_lut_commit(&dev);
    assert(!dev.kep_lut_pending);
    assert(dev.kep_lut_active_buffer == 1U);

    /* A property change uploads the spare buffer 0; a pre-submit retry reuses
     * the already-prepared buffer 0 instead of rotating into active buffer 1. */
    assert(kms_kepler_lut_prepare(&dev, lut, 256U, true) == 0);
    assert(dev.kep_lut_buffer == 0U);
    assert(dev.kep_lut_active_buffer == 1U);
    assert(dev.kep_lut_pending);
    assert(dev.kep_lut_origin == (u32)(0x00400000ULL >> 8));
    assert(rd16(&va[0U]) == 0x6000U + kep_lut_extract14(lut[0].red));
    memset(va + NV_KEP_LUT_BUFFER_STRIDE, 0xaa, NV_KEP_LUT_BUFFER_STRIDE);
    assert(kms_kepler_lut_prepare(&dev, lut, 256U, true) == 0);
    assert(dev.kep_lut_buffer == 0U);
    assert(dev.kep_lut_active_buffer == 1U);
    assert(dev.kep_lut_pending);
    assert(va[NV_KEP_LUT_BUFFER_STRIDE] == 0xaaU);
    kms_kepler_lut_commit(&dev);
    assert(!dev.kep_lut_pending);
    assert(dev.kep_lut_active_buffer == 0U);

    /* 1024 entries select the 1025-entry interpolate mode and upload into the
     * other buffer. */
    assert(kms_kepler_lut_prepare(&dev, lut, 1024U, false) == 0);
    assert(dev.kep_lut_size == 1024U);
    assert(dev.kep_lut_buffer == 1U);
    kms_kepler_lut_commit(&dev);
    assert(!dev.kep_lut_pending);
    assert(dev.kep_lut_active_buffer == 1U);
    assert(dev.kep_lut_lo == (NV_KEP_LUT_LO_ENABLE | NV_KEP_LUT_MODE_1025));
    assert(rd16(&va[NV_KEP_LUT_BUFFER_STRIDE + 1024U * 8U + 4U]) ==
           0x6000U + kep_lut_extract14(lut[1023U].blue));

    /* Disabled / invalid states. */
    assert(kms_kepler_lut_prepare(&dev, NULL, 0U, false) == 0);
    assert(!dev.kep_lut_active);
    assert(kms_kepler_lut_prepare(&dev, lut, 100U, true) == -22);
    dev.kep_lut_ready = false;
    assert(kms_kepler_lut_prepare(&dev, lut, 1024U, true) == -95);
    return 0;
}
"""


class TestModesetGammaLut(unittest.TestCase):
    def test_drm_color_management_wiring(self) -> None:
        drm = (ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c").read_text(encoding="utf-8")
        self.assertIn("drm_mode_crtc_set_gamma_size(&nv_dev->crtcs[i].base, 256)", drm)
        self.assertIn("drm_crtc_enable_color_mgmt(&nv_dev->crtcs[i].base,", drm)
        self.assertIn("0U, false, 1024U", drm)
        self.assertIn("commit.gamma_lut_size =", drm)
        self.assertIn("commit.gamma_lut_changed = crtc_state->color_mgmt_changed", drm)
        self.assertIn("drm_color_lut_size(crtc_state->gamma_lut)", drm)

    def test_base_channel_routes_output_through_head_lut(self) -> None:
        source = MODESET.read_text(encoding="utf-8")
        self.assertRegex(source, r"#define NV_KEP_BASE_OUTPUT_LUT_LO\s+0x0e8U")
        self.assertRegex(source, r"#define NV_KEP_BASE_OUTPUT_LUT_CORE\s+0x40000000U")
        commit = extract_function(source, "static int kms_kepler_b1_commit_head(")
        push = re.search(
            r"NV_KEP_BASE_OUTPUT_LUT_LO,\s*NV_KEP_BASE_OUTPUT_LUT_CORE", commit
        )
        self.assertIsNotNone(push)
        self.assertIn("NV_KEP_BASE_UPDATE, base_update", commit[push.end():])

    def test_lut_prepare_and_extract(self) -> None:
        source = MODESET.read_text(encoding="utf-8")
        consts = "\n".join(
            line for line in source.splitlines()
            if re.match(r"^#define\s+NV_KEP_(HEAD_LUT_(LO|HI|DMA)|LUT_)", line)
        )
        code = (
            HARNESS
            .replace("__include_constants__", consts)
            .replace("__include_extract__", extract_function(source, "static u16 kep_lut_extract14("))
            .replace("__include_prepare__", extract_function(source, "static int kms_kepler_lut_prepare("))
            .replace("__include_commit__", extract_function(source, "static void kms_kepler_lut_commit("))
        )
        with tempfile.TemporaryDirectory() as tmp:
            cfile = Path(tmp) / "test.c"
            exe = Path(tmp) / "test"
            cfile.write_text(code, encoding="utf-8")
            subprocess.run(cc_cmd() + ["-Wall", "-Wextra", "-Werror", "-O0", "-o", str(exe), str(cfile)], check=True)
            subprocess.run([str(exe)], check=True)


if __name__ == "__main__":
    unittest.main()
