#!/usr/bin/env python3
"""Compiled-C checks for the Kepler B1 surface/range validator (PR #1951 task 06)."""

from pathlib import Path
import os
import shlex
import subprocess
import tempfile
import unittest

MODESET = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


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

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define EINVAL 22
#define EOPNOTSUPP 95
#define check_mul_overflow(a, b, d) __builtin_mul_overflow((a), (b), (d))
#define check_add_overflow(a, b, d) __builtin_add_overflow((a), (b), (d))
#define NV_DRM_FMT_XRGB8888 0x34325258U
#define NV_DRM_FMT_ARGB8888 0x1U
#define NV_DRM_FMT_XBGR8888 0x34324258U
#define NV_DRM_FMT_ABGR8888 0x34324258U + 1U
#define NV_DRM_FMT_XBGR2101010 0x34324358U
#define NV_DRM_FMT_ABGR2101010 0x34324358U + 1U
#define NV_DRM_FMT_RGB565 0x16U
#define NV_KEP_BASE_FORMAT_A8R8G8B8 0xcfU
#define NV_KEP_BASE_FORMAT_A8B8G8R8 0xd5U
#define NV_KEP_BASE_FORMAT_A2B10G10R10 0xd1U
#define NV_KEP_BASE_FORMAT_R5G6B5 0xe8U

struct nv_rs_kms_memory {
    u64 size;
    u64 vram_offset;
    u64 vram_token;
    u32 rm_mem_handle;
    u8 no_scanout;
    u8 is_vidmem;
};
struct nv_rs_kms_device { int unused; };
struct nv_rs_kms_head_commit {
    u32 fb_width, fb_height, fb_pitch, fb_format, fb_offset;
    struct nv_rs_kms_memory *primary_mem;
};

__include_format__
__include_mem_helpers__
__include_validator__

static struct nv_rs_kms_memory mem = {
    .size = 8ULL * 1024 * 1024,
    .vram_offset = 0x100000ULL,
    .vram_token = 1,
    .is_vidmem = 1,
};
static struct nv_rs_kms_device dev;

static void set_commit(struct nv_rs_kms_head_commit *c, u32 pitch, u32 off)
{
    c->fb_width = 64;
    c->fb_height = 64;
    c->fb_pitch = pitch;
    c->fb_format = NV_DRM_FMT_XRGB8888;
    c->fb_offset = off;
    c->primary_mem = &mem;
}

int main(void)
{
    struct nv_rs_kms_head_commit c;
    u32 fb_off = 0xdeadbeefU;

    set_commit(&c, 256, 0x1000);
    assert(kms_kepler_b1_validate_surface(&dev, &c, false, 0, &fb_off) == 0);
    assert(fb_off == 0x1010U);

    /* Out-of-range fb_offset must fail before the coarse address is encoded. */
    set_commit(&c, 256, 0x80000000U);
    assert(kms_kepler_b1_validate_surface(&dev, &c, false, 0, &fb_off) != 0);

    /* A 255-byte offset cannot be represented at 256-byte granularity. */
    set_commit(&c, 256, 0xffU);
    assert(kms_kepler_b1_validate_surface(&dev, &c, false, 0, &fb_off) != 0);

    /* Linear pitch must be 256-aligned and fit the 13-bit field. */
    set_commit(&c, 255, 0);
    assert(kms_kepler_b1_validate_surface(&dev, &c, false, 0, &fb_off) != 0);
    set_commit(&c, 0x200000U, 0);
    assert(kms_kepler_b1_validate_surface(&dev, &c, false, 0, &fb_off) != 0);

    /* Block-linear pitch must be 64-aligned and fit the 13-bit field. */
    set_commit(&c, 63, 0);
    assert(kms_kepler_b1_validate_surface(&dev, &c, true, 4, &fb_off) != 0);
    set_commit(&c, 64 * 0x2000U, 0);
    assert(kms_kepler_b1_validate_surface(&dev, &c, true, 4, &fb_off) != 0);
    set_commit(&c, 256, 0);
    assert(kms_kepler_b1_validate_surface(&dev, &c, true, 6, &fb_off) != 0);

    /* A 64x64 XRGB tiled surface with blockh=4 needs 16 GOBs = 32 KiB. */
    mem.size = 32 * 1024;
    set_commit(&c, 256, 0);
    assert(kms_kepler_b1_validate_surface(&dev, &c, true, 4, &fb_off) == 0);
    mem.size = 32 * 1024 - 1;
    assert(kms_kepler_b1_validate_surface(&dev, &c, true, 4, &fb_off) != 0);
    mem.size = 8ULL * 1024 * 1024;

    /* The footprint includes fb_offset. */
    set_commit(&c, 256, 4096);
    assert(kms_kepler_b1_validate_surface(&dev, &c, true, 4, &fb_off) == 0);
    mem.size = 32 * 1024 + 4095;
    assert(kms_kepler_b1_validate_surface(&dev, &c, true, 4, &fb_off) != 0);
    mem.size = 8ULL * 1024 * 1024;

    /* Wrong backing/layout are refused rather than silently scanned. */
    mem.is_vidmem = 0;
    set_commit(&c, 256, 0);
    assert(kms_kepler_b1_validate_surface(&dev, &c, false, 0, &fb_off) != 0);
    mem.is_vidmem = 1;
    mem.vram_token = 0;
    assert(kms_kepler_b1_validate_surface(&dev, &c, false, 0, &fb_off) != 0);
    mem.vram_token = 1;
    mem.no_scanout = 1;
    assert(kms_kepler_b1_validate_surface(&dev, &c, false, 0, &fb_off) != 0);
    mem.no_scanout = 0;
    c.fb_format = 0x1234U;
    assert(kms_kepler_b1_validate_surface(&dev, &c, false, 0, &fb_off) != 0);

    puts("ok");
    return 0;
}
"""


class TestB1CommitValidation(unittest.TestCase):
    def test_validator(self):
        source = MODESET.read_text()
        fmt = extract_function(source, "static u32 kms_kepler_base_format(")
        mem_scannable = extract_function(source, "static int kms_kepler_b1_mem_scannable(")
        mem_address = extract_function(source, "static int kms_kepler_b1_mem_address(")
        val = extract_function(source, "static int kms_kepler_b1_validate_surface(")
        code = (HARNESS.replace("__include_format__", fmt)
                .replace("__include_mem_helpers__", mem_scannable + "\n\n" + mem_address)
                .replace("__include_validator__", val))
        with tempfile.TemporaryDirectory() as d:
            cfile = Path(d) / "test.c"
            cfile.write_text(code)
            exe = Path(d) / "test"
            subprocess.run(cc_cmd() + ["-Wall", "-Werror", "-O0", "-o", str(exe), str(cfile)], check=True)
            out = subprocess.run([str(exe)], check=True, capture_output=True, text=True)
            self.assertEqual(out.stdout.strip(), "ok")


if __name__ == "__main__":
    unittest.main()
