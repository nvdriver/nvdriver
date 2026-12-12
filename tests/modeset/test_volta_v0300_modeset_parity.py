#!/usr/bin/env python3
"""Offline parity tests for Volta NvDisplay v03_00 (0xC370/C37D/C37E/C37B/C37A) KMS scanout.

Compiles and executes extracted C logic directly from
`kernel-open/nvidia-modeset/nvidia_rs_modeset.c` against `[BIN-580]` R580 ground truth
(`nv-modeset-kernel.o_binary` + `nv-kernel.o_binary`) and checks non-regression across
Turing/Ampere/Ada/Blackwell (`>= 0xC57D`) as well as pre-GSP DRM integration.
"""

import ctypes
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MODESET_SRC = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
DRM_SRC = ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"


def extract_function(source: str, prefix: str) -> str:
    start = source.index(prefix)
    end = source.index("\n}", start) + 2
    return source[start:end]


def extract_defines(source: str, prefixes: tuple[str, ...]) -> str:
    lines = []
    continuation = False
    for line in source.splitlines():
        if continuation:
            lines.append(line)
            continuation = line.rstrip().endswith("\\")
            continue
        if any(line.startswith(f"#define {p}") for p in prefixes):
            lines.append(line)
            continuation = line.rstrip().endswith("\\")
    return "\n".join(lines)


def fourcc(a: str, b: str, c: str, d: str) -> int:
    return ord(a) | (ord(b) << 8) | (ord(c) << 16) | (ord(d) << 24)


def nv_bl_modifier(sector: int, gen: int, kind: int, gob: int) -> int:
    # DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(0, sector, gen, kind, gob)
    val = (
        0x10
        | (gob & 0xF)
        | ((kind & 0xFF) << 12)
        | ((gen & 0x3) << 20)
        | ((sector & 0x1) << 22)
        | ((sector & 0x6) << 25)
    )
    return (0x03 << 56) | val


class VoltaV0300ModesetParityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.modeset = MODESET_SRC.read_text()
        cls.drm = DRM_SRC.read_text()

    def test_core_c37d_and_turing_plus_methods(self):
        """Verify 0x1004, 0x100C, 0x1010, 0x2004, 0x2030, 0x2098, 0x209C on C37D and >= C57D."""
        defines = extract_defines(self.modeset, ("NVDISP_", "NV_FOURCC", "NV_DRM_FMT_"))
        commit = extract_function(self.modeset, "static int kms_hw_commit_head(")
        cursor_fn = extract_function(self.modeset, "static void kms_hw_push_cursor_core(")
        size_fn = extract_function(self.modeset, "static u32 nvdisp_cursor_size_code(")
        dis_fn = extract_function(self.modeset, "static u32 nvdisp_cursor_ctrl_disabled(")
        bpc_fn = extract_function(self.modeset, "static bool nvdisp_fourcc_is_10bpc(")

        # Extract the exact Core window/head bounds + scale + OR control block from kms_hw_commit_head.
        sel_lines = [
            line for line in commit.splitlines()
            if re.search(r"\bbool is_c\d+d_plus =", line)
        ]
        self.assertEqual(len(sel_lines), 2, "expected is_c57d_plus and is_c67d_plus predicates")

        ctrl_or_m = re.search(r"u32 ctrl_or =.*?;", commit, re.S)
        self.assertIsNotNone(ctrl_or_m)

        max_scale_m = re.search(
            r"if \(dev->caps\.core_channel_class >= 0x[0-9a-f]+U\)\s*\{\s*"
            r"nvdisp_pb_push1\([^;]*NVDISP_CORE_WIN_MAX_SCALE_OFF[^;]*;\s*\}",
            commit,
            re.S,
        )
        self.assertIsNotNone(max_scale_m, "NVDISP_CORE_WIN_MAX_SCALE_OFF emission block missing")

        calls = re.findall(r"nvdisp_pb_push1\(.*?\);", commit, re.S)
        fmt_calls = [c for c in calls if "NVDISP_CORE_WIN_FMT_BOUNDS_OFF" in c]
        usage_calls = [c for c in calls if "NVDISP_CORE_WIN_USAGE_BOUNDS_OFF" in c]
        head_usage_calls = [c for c in calls if "NVDISP_HEAD_SET_USAGE_BOUNDS" in c]
        ctrl_or_calls = [c for c in calls if "NVDISP_HEAD_SET_CONTROL_OR" in c]
        self.assertEqual(len(fmt_calls), 1)
        self.assertEqual(len(usage_calls), 1)
        self.assertEqual(len(head_usage_calls), 1)
        self.assertEqual(len(ctrl_or_calls), 1)

        program = "\n".join([
            r"""
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
struct nv_rs_kms_device { struct { u32 core_channel_class; } caps; u32 core_pb, core_put; };
struct memory { bool is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle; };
struct nv_rs_kms_head_commit { struct memory *cursor_mem; u32 cursor_w; u32 fb_format; };
static u32 payload[0x3000 / 4];
static uint8_t written[0x3000 / 4];
static void nvdisp_pb_push1(u32 *pb, u32 *put, u32 method, u32 word) {
    (void)pb; (void)put;
    payload[method / 4] = word;
    written[method / 4] = 1;
}
""",
            defines,
            size_fn,
            bpc_fn,
            dis_fn,
            cursor_fn,
            r"""
void run_core(u32 core, u32 width, u32 fb_fmt, u32 cursor_w) {
    struct nv_rs_kms_device device = {{core}, 0, 0}, *dev = &device;
    struct { u32 hdisplay; u32 flags; } mode = {width, 0}, *m = &mode;
    struct memory mem = {true, 0x10000, 0x1234};
    struct nv_rs_kms_head_commit c = {cursor_w ? &mem : 0, cursor_w, fb_fmt};
    const struct nv_rs_kms_head_commit *commit = &c;
    u32 hbase = 0x2000, win = 0;
    bool is_10bpc = nvdisp_fourcc_is_10bpc(commit->fb_format);
    memset(payload, 0, sizeof(payload));
    memset(written, 0, sizeof(written));
""",
            "\n".join(sel_lines),
            "    (void)is_c67d_plus;",
            ctrl_or_m.group(0),
            fmt_calls[0],
            max_scale_m.group(0),
            usage_calls[0],
            ctrl_or_calls[0],
            head_usage_calls[0],
            "    kms_hw_push_cursor_core(dev, hbase, commit);",
            r"""
}
u32 get_word(u32 method) { return payload[method / 4]; }
u32 was_written(u32 method) { return written[method / 4]; }
""",
        ])

        with tempfile.TemporaryDirectory() as tmp:
            lib_path = Path(tmp) / "core_parity.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Werror", "-x", "c", "-", "-o", lib_path],
                input=program,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(lib_path))
            lib.run_core.argtypes = [ctypes.c_uint32] * 4
            lib.get_word.argtypes = [ctypes.c_uint32]
            lib.get_word.restype = ctypes.c_uint32
            lib.was_written.argtypes = [ctypes.c_uint32]
            lib.was_written.restype = ctypes.c_uint32

            xrgb = fourcc("X", "R", "2", "4")
            xbgr10 = fourcc("X", "B", "3", "0")

            # Volta 0xC37D:
            for width in (640, 1920, 3840, 7680, 16384):
                lib.run_core(0xC37D, width, xrgb, 0)
                fmt_bounds = lib.get_word(0x1004)
                self.assertEqual(fmt_bounds, 0x0E)
                self.assertEqual(fmt_bounds & (1 << 17), 0, "bit 17 is reserved on 0xC37D")
                self.assertLessEqual(fmt_bounds, 0x0001FFFF)
                # 0x100C MAX_INPUT_SCALE_FACTOR emitted as 1.0x (0x04000400) on 0xC37D!
                self.assertEqual(lib.was_written(0x100C), 1)
                self.assertEqual(lib.get_word(0x100C), 0x04000400)
                # 0x1010 WINDOW_USAGE_BOUNDS: 0x00120000 | ((width + 22) & 0x7fff)
                self.assertEqual(lib.get_word(0x1010), 0x00120000 | ((width + 22) & 0x7FFF))
                # 0x2004 CONTROL_OR: 8bpc=0x41, no EXT_PACKET_WIN_NONE bits [31:26] on C37D
                self.assertEqual(lib.get_word(0x2004), 0x00000041)
                # 0x2030 HEAD_USAGE_BOUNDS: 0x4 on C37D
                self.assertEqual(lib.get_word(0x2030), 0x4)
                # 0x209C cursor disable = 0 on C37D
                self.assertEqual(lib.get_word(0x209C), 0)

            # Volta 0xC37D 10bpc + cursor enabled:
            lib.run_core(0xC37D, 3840, xbgr10, 64)
            self.assertEqual(lib.get_word(0x2004), 0x00000051)
            self.assertEqual(lib.was_written(0x2098), 1)
            self.assertEqual(lib.get_word(0x2098), 0)
            self.assertEqual(lib.get_word(0x209C), 0x800001CF)

            # Turing 0xC57D, Ampere 0xC67D, Ada 0xC77D, Blackwell 0xC97D non-regression:
            for core in (0xC57D, 0xC67D, 0xC77D, 0xC97D):
                lib.run_core(core, 3840, xrgb, 0)
                self.assertEqual(lib.get_word(0x1004), 0x0E)
                self.assertEqual(lib.was_written(0x100C), 1)
                self.assertEqual(lib.get_word(0x100C), 0x04000400)
                self.assertEqual(lib.get_word(0x1010), 0x10110000 | (3840 + 22))
                self.assertEqual(lib.get_word(0x2004), (0x3F << 26) | 0x41)
                self.assertEqual(lib.get_word(0x2030), 0x1014)
                self.assertEqual(lib.get_word(0x209C), 0xCF if core >= 0xC67D else 0)

            # Synthetic / zero class skips 0x100C:
            lib.run_core(0, 1920, xrgb, 0)
            self.assertEqual(lib.was_written(0x100C), 0)

    def test_window_c37e_formats_tearing_update_and_storage(self):
        """Verify 0x022C formats (XBGR2101010=0xD1), 0x0308 tearing, 0x0200 UPDATE=0, 0x0228 storage."""
        defines = extract_defines(self.modeset, ("NVDISP_", "NV_FOURCC", "NV_DRM_FMT_"))
        fmt_fn = extract_function(self.modeset, "static u32 nvdisp_fourcc_to_hw_fmt(")
        commit = extract_function(self.modeset, "static int kms_hw_commit_head(")

        # Extract the exact `if (will_flip) { ... }` body from kms_hw_commit_head.
        wf_start = commit.index("if (will_flip) {")
        wf_end = commit.index("nvdisp_pb_kickoff(win_ctrl", wf_start)
        wf_body = commit[wf_start + len("if (will_flip) {"):wf_end]

        program = "\n".join([
            r"""
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
struct nv_rs_kms_memory {
    uint8_t block_linear;
    uint8_t is_vidmem;
    u64 vram_offset;
    u32 rm_ctxdma_handle;
};
struct nv_rs_kms_device {
    struct { u32 window_channel_class; } caps;
    u32 win_pb[4], win_put[4];
};
struct nv_rs_kms_head_commit {
    struct nv_rs_kms_memory *primary_mem;
    u64 primary_dma_addr;
    u32 fb_width, fb_height, fb_pitch, fb_format;
    u64 fb_modifier, fb_offset;
    uint8_t tearing;
};
static u32 wpayload[0x800 / 4];
static uint8_t wwritten[0x800 / 4];
static void nvdisp_pb_push1(u32 *pb, u32 *put, u32 method, u32 word) {
    (void)pb; (void)put;
    wpayload[method / 4] = word;
    wwritten[method / 4] = 1;
}
""",
            defines,
            fmt_fn,
            r"""
u32 map_fmt(u32 fcc) { return nvdisp_fourcc_to_hw_fmt(fcc); }
void run_win(u32 win_class, u32 fb_fmt, u64 fb_mod, u32 tearing, u32 pitch, u32 ctxdma) {
    struct nv_rs_kms_device device = {{win_class}, {0}, {0}}, *dev = &device;
    struct nv_rs_kms_memory mem = {0, 1, 0x200000ULL, ctxdma};
    struct nv_rs_kms_head_commit c = {
        &mem, 0, 1920, 1080, pitch, fb_fmt, fb_mod, 0x1000ULL, (uint8_t)tearing
    };
    const struct nv_rs_kms_head_commit *commit = &c;
    u32 head = 0;
    memset(wpayload, 0, sizeof(wpayload));
    memset(wwritten, 0, sizeof(wwritten));
""",
            wf_body,
            r"""
out_cursor_imm:
    return;
}
u32 get_win(u32 method) { return wpayload[method / 4]; }
u32 win_written(u32 method) { return wwritten[method / 4]; }
""",
        ])

        with tempfile.TemporaryDirectory() as tmp:
            lib_path = Path(tmp) / "win_parity.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Werror", "-x", "c", "-", "-o", lib_path],
                input=program,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(lib_path))
            lib.map_fmt.argtypes = [ctypes.c_uint32]
            lib.map_fmt.restype = ctypes.c_uint32
            lib.run_win.argtypes = [
                ctypes.c_uint32,
                ctypes.c_uint32,
                ctypes.c_uint64,
                ctypes.c_uint32,
                ctypes.c_uint32,
                ctypes.c_uint32,
            ]
            lib.get_win.argtypes = [ctypes.c_uint32]
            lib.get_win.restype = ctypes.c_uint32
            lib.win_written.argtypes = [ctypes.c_uint32]
            lib.win_written.restype = ctypes.c_uint32

            # [BIN-580] _nv000182kms .rodata+0x276c0 format map:
            expected_fmts = {
                fourcc("R", "G", "1", "6"): 0xE8,
                fourcc("A", "R", "2", "4"): 0xCF,
                fourcc("X", "R", "2", "4"): 0xE6,
                fourcc("A", "B", "2", "4"): 0xD5,
                fourcc("X", "B", "2", "4"): 0xF9,
                fourcc("A", "B", "3", "0"): 0xD1,
                fourcc("X", "B", "3", "0"): 0xD1,  # NOT 0x22 XRBIAS!
                fourcc("A", "B", "4", "H"): 0xCA,
                fourcc("X", "B", "4", "H"): 0xCA,
            }
            for fcc, hw in expected_fmts.items():
                self.assertEqual(lib.map_fmt(fcc), hw, f"fourcc {fcc:#x}")

            xbgr10 = fourcc("X", "B", "3", "0")
            # Tearing vs vsync across Volta 0xC37E and Turing/Ampere/Blackwell:
            for win_class in (0xC37E, 0xC57E, 0xC67E, 0xC97E):
                # Vsync pitch flip:
                lib.run_win(win_class, xbgr10, 0, 0, 7680, 0x000A0001)
                self.assertEqual(lib.get_win(0x022C), 0xD1)
                self.assertEqual(lib.get_win(0x0228), 0x00 if win_class >= 0xC67E else 0x10)
                self.assertEqual(lib.win_written(0x0308), 1)
                self.assertEqual(lib.get_win(0x0308), 0x00000001)
                self.assertEqual(lib.win_written(0x0200), 1, "vsync flip must submit WIN_UPDATE")
                self.assertEqual(lib.get_win(0x0200), 0x00000000)
                if win_class < 0xC97E:
                    self.assertEqual(lib.get_win(0x0240), 0x000A0001)
                    self.assertEqual(lib.get_win(0x0260), 0x1000 >> 8)

                # Immediate / tearing flip:
                lib.run_win(win_class, xbgr10, 0, 1, 7680, 0x000A0001)
                self.assertEqual(lib.win_written(0x0308), 1)
                self.assertEqual(lib.get_win(0x0308), 0x00000010, "tearing must use SET_PRESENT_CONTROL=0x10")
                self.assertEqual(lib.win_written(0x0200), 1, "tearing flip must submit WIN_UPDATE")
                self.assertEqual(lib.get_win(0x0200), 0x00000000, "WIN_UPDATE bit 0 is RELEASE_ELV, never tearing")

            # Volta Block Linear modifier: gen=0, kind=0xFE, sector=1, gob=0..5
            for gob in range(6):
                mod = nv_bl_modifier(sector=1, gen=0, kind=0xFE, gob=gob)
                lib.run_win(0xC37E, xbgr10, mod, 0, 7680, 0x000A0001)
                self.assertEqual(lib.get_win(0x0228), gob, f"Volta BL gob={gob}")

    def test_cursor_imm_pio_6bit_free_mask_and_window_imm_dma_pushbuf(self):
        """Compile and run production nvdisp_win_imm_submit(), nvdisp_cursor_pio_*(), and FE DEALLOC checks."""
        defines = extract_defines(self.modeset, ("NV_UDISP_", "NVDISP_", "NV_PDISP_FE_"))
        pb_push = extract_function(self.modeset, "static inline void nvdisp_pb_push1(")
        pb_kick = extract_function(self.modeset, "static inline void nvdisp_pb_kickoff(")
        win_imm_submit = extract_function(self.modeset, "static void nvdisp_win_imm_submit(")
        cur_room = extract_function(self.modeset, "static bool nvdisp_cursor_pio_has_room(")
        cur_move = extract_function(self.modeset, "static bool nvdisp_cursor_pio_move(")
        pri_fault = extract_function(self.modeset, "static inline bool kms_is_pri_fault_word(")
        chn_quiesced = extract_function(self.modeset, "static bool kms_v0300_chn_is_quiesced(")

        program = "\n".join([
            r"""
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
typedef uint32_t u32;
typedef int16_t s16;
typedef int32_t s32;
typedef uint64_t u64;
#define __iomem
#define WRITE_ONCE(x, v) ((x) = (v))
#define wmb() ((void)0)
struct nv_rs_modeset_dma_buf { void *cpu_va; u64 dma_addr; u64 size; void *os_handle; };
static uint8_t mmio[0x60000];
static uint8_t fe_page[0x1000];
static u32 write_log_off[16];
static u32 write_log_val[16];
static u32 write_count;
static inline u32 readl(const void *p) {
    u32 v;
    memcpy(&v, p, sizeof(v));
    return v;
}
static inline void writel(u32 v, void *p) {
    u32 off = (u32)((const uint8_t *)p - mmio);
    memcpy(p, &v, sizeof(v));
    if (write_count < 16) {
        write_log_off[write_count] = off;
        write_log_val[write_count] = v;
        write_count++;
    }
}
""",
            defines,
            pri_fault,
            chn_quiesced,
            pb_push,
            pb_kick,
            win_imm_submit,
            cur_room,
            cur_move,
            r"""
void reset_mmio(u32 head, u32 free_val) {
    memset(mmio, 0, sizeof(mmio));
    write_count = 0;
    u32 off = NV_UDISP_CURSOR_IMM_OFFSET + head * NV_UDISP_CHANNEL_STRIDE + 0x008U;
    memcpy(mmio + off, &free_val, sizeof(free_val));
}
u32 call_cursor_has_room(u32 head) {
    return nvdisp_cursor_pio_has_room(mmio, head) ? 1U : 0U;
}
u32 call_cursor_move(u32 head, s32 x, s32 y) {
    return nvdisp_cursor_pio_move(mmio, head, x, y) ? 1U : 0U;
}
u32 get_write_count(void) { return write_count; }
u32 get_write_off(u32 i) { return write_log_off[i]; }
u32 get_write_val(u32 i) { return write_log_val[i]; }

static u32 ring_words[1024];
u32 run_win_imm_dma(u32 head, s32 x, s32 y) {
    struct nv_rs_modeset_dma_buf pb = { ring_words, 0x100000ULL, 4096ULL, 0 };
    u32 put = 0;
    memset(ring_words, 0, sizeof(ring_words));
    write_count = 0;
    nvdisp_win_imm_submit(mmio, head, &pb, &put, (s16)x, (s16)y);
    return put;
}
u32 get_ring_word(u32 idx) { return ring_words[idx]; }

u32 check_fe_dealloc(u32 ch_class, u32 inst, u32 reg_off, u32 raw_val, u32 im0_val,
                     u32 needs_im0_inv, u32 pass_null) {
    memset(fe_page, 0xff, sizeof(fe_page));
    if (reg_off + 4U <= sizeof(fe_page))
        memcpy(fe_page + reg_off, &raw_val, sizeof(raw_val));
    memcpy(fe_page + NV_PDISP_FE_INST_MEM0_OFF, &im0_val, sizeof(im0_val));
    return kms_v0300_chn_is_quiesced(pass_null ? 0 : fe_page, ch_class, inst,
                                     needs_im0_inv != 0U) ? 1U : 0U;
}
""",
        ])

        with tempfile.TemporaryDirectory() as tmp:
            lib_path = Path(tmp) / "imm_parity.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Werror", "-x", "c", "-", "-o", lib_path],
                input=program,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(lib_path))
            lib.reset_mmio.argtypes = [ctypes.c_uint32, ctypes.c_uint32]
            lib.call_cursor_has_room.argtypes = [ctypes.c_uint32]
            lib.call_cursor_has_room.restype = ctypes.c_uint32
            lib.call_cursor_move.argtypes = [ctypes.c_uint32, ctypes.c_int32, ctypes.c_int32]
            lib.call_cursor_move.restype = ctypes.c_uint32
            lib.get_write_count.restype = ctypes.c_uint32
            lib.get_write_off.argtypes = [ctypes.c_uint32]
            lib.get_write_off.restype = ctypes.c_uint32
            lib.get_write_val.argtypes = [ctypes.c_uint32]
            lib.get_write_val.restype = ctypes.c_uint32
            lib.run_win_imm_dma.argtypes = [ctypes.c_uint32, ctypes.c_int32, ctypes.c_int32]
            lib.run_win_imm_dma.restype = ctypes.c_uint32
            lib.get_ring_word.argtypes = [ctypes.c_uint32]
            lib.get_ring_word.restype = ctypes.c_uint32
            lib.check_fe_dealloc.argtypes = [ctypes.c_uint32] * 7
            lib.check_fe_dealloc.restype = ctypes.c_uint32

            # CursorImm FREE[5:0] mask: upper bits (e.g. bit 6 = 0x40), PCIe 0xFFFFFFFF bus-loss,
            # and 0xBAD0xxxx PRI fault words must NOT satisfy >= 2!
            for bad_free in (
                0x00, 0x01, 0x40, 0x41, 0xFFFF_FFC0, 0xFFFF_FFC1,
                0xFFFF_FFFF, 0xBAD0_0042, 0xBADF_FFFF,
            ):
                lib.reset_mmio(2, bad_free)
                self.assertEqual(lib.call_cursor_has_room(2), 0, f"free={bad_free:#x}")
                self.assertEqual(lib.call_cursor_move(2, 100, 200), 0, f"free={bad_free:#x}")
                self.assertEqual(lib.get_write_count(), 0)

            # Valid FREE[5:0] >= 2 writes CURS(head) +0x208 then +0x200:
            lib.reset_mmio(1, 0x42)
            self.assertEqual(lib.call_cursor_has_room(1), 1)
            self.assertEqual(lib.call_cursor_move(1, -16, -8), 1)
            self.assertEqual(lib.get_write_count(), 2)
            self.assertEqual(lib.get_write_off(0), 0x58000 + 0x1000 + 0x208)
            self.assertEqual(lib.get_write_val(0), 0xFFF8FFF0)
            self.assertEqual(lib.get_write_off(1), 0x58000 + 0x1000 + 0x200)
            self.assertEqual(lib.get_write_val(1), 0)

            # Production nvdisp_win_imm_submit() DMA pushbuffer: exact [BIN-580] 0x00040208 + pos,
            # 0x00040200 + 0, kicked off at WINIM(head) = disp_bar0 + 0x30000 + head*0x1000.
            put = lib.run_win_imm_dma(3, 320, 240)
            self.assertEqual(put, 16)
            self.assertEqual(lib.get_ring_word(0), 0x00040208)
            self.assertEqual(lib.get_ring_word(1), (240 << 16) | 320)
            self.assertEqual(lib.get_ring_word(2), 0x00040200)
            self.assertEqual(lib.get_ring_word(3), 0x00000000)
            self.assertEqual(lib.get_write_count(), 1)
            self.assertEqual(lib.get_write_off(0), 0x30000 + 3 * 0x1000)
            self.assertEqual(lib.get_write_val(0), 16)

            # Negative signed coordinates through production nvdisp_win_imm_submit():
            put = lib.run_win_imm_dma(1, -16, -8)
            self.assertEqual(put, 16)
            self.assertEqual(lib.get_ring_word(0), 0x00040208)
            self.assertEqual(lib.get_ring_word(1), 0xFFF8FFF0)
            self.assertEqual(lib.get_ring_word(2), 0x00040200)
            self.assertEqual(lib.get_ring_word(3), 0x00000000)
            self.assertEqual(lib.get_write_off(0), 0x30000 + 1 * 0x1000)

            # Volta FE CHNSTATUS DEALLOC + FE_INST_MEM0.VALID confirmation:
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 0, 0x630, 0x00000000, 0x9, 0, 0), 1)
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 1, 0x630, 0x00000000, 0x0, 0, 0), 0)  # bad Core inst
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 0, 0x630, 0x000B0000, 0x0, 0, 0), 0)  # IDLE
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 0, 0x630, 0xFFFFFFFF, 0x0, 0, 0), 0)  # GPU lost
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 0, 0x630, 0xBAD00000, 0x0, 0, 0), 0)  # PRI fault
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 0, 0x630, 0x00000000, 0x0, 0, 1), 0)  # NULL BAR0
            # crc_busy requires FE_INST_MEM0.VALID (bit 3 = 0x8) == 0 in addition to Core DEALLOC:
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 0, 0x630, 0x00000000, 0x9, 1, 0), 0)  # INST_MEM0 valid
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 0, 0x630, 0x00000000, 0xFFFFFFFF, 1, 0), 0)
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 0, 0x630, 0x00000000, 0xBAD00000, 1, 0), 0)
            self.assertEqual(lib.check_fe_dealloc(0xC37D, 0, 0x630, 0x00000000, 0x0, 1, 0), 1)  # INST_MEM0 invalid
            self.assertEqual(lib.check_fe_dealloc(0xC37E, 2, 0x664 + 8, 0x00100000, 0x0, 0, 0), 1)  # bit 20 outside [19:16]
            self.assertEqual(lib.check_fe_dealloc(0xC37E, 2, 0x664 + 8, 0x00040000, 0x0, 0, 0), 0)  # IDLE
            self.assertEqual(lib.check_fe_dealloc(0xC37B, 3, 0x6E4 + 12, 0x00000000, 0x0, 0, 0), 1)
            self.assertEqual(lib.check_fe_dealloc(0xC37B, 3, 0x6E4 + 12, 0x00040000, 0x0, 0, 0), 0)  # IDLE
            self.assertEqual(lib.check_fe_dealloc(0xC37B, 3, 0x6E4 + 12, 0xFFFFFFFF, 0x0, 0, 0), 0)

    def test_source_conformance_window_imm_cursor_naming_and_pre_gsp_volta(self):
        """Ensure zero WindowImm PIO writes, CWE-862 auth, DEALLOC retention, cursor cache invalidation, and no is_gsp_rm skips."""
        # 1. Stale macro and buggy +0x38000 offset completely removed.
        self.assertNotIn("NVDISP_HEAD_SET_STORAGE_CURSOR", self.modeset)
        self.assertIn("NVDISP_HEAD_SET_PRESENT_CTRL_CURSOR", self.modeset)
        self.assertNotIn("0x38000", self.modeset)
        self.assertIn("#define NV_UDISP_WIN_IMM_OFFSET        0x00030000U", self.modeset)

        # 2. nv_rs_modeset_set_layer_position must enforce display-control authority under lock
        #    through DMA submission via nvdisp_win_imm_submit(), and NEVER perform PIO writel.
        set_pos = extract_function(self.modeset, "static long nv_rs_modeset_set_layer_position(")
        self.assertNotIn("writel(", set_pos, "WindowImm is a DMA channel, never PIO")
        owner_lock_pos = set_pos.index("mutex_lock(&nv_rs_modeset_owner_lock);")
        file_lock_pos = set_pos.index("mutex_lock(&f->lock);")
        auth_pos = set_pos.index("nv_rs_modeset_can_flip_locked(f, dev)")
        kms_lock_pos = set_pos.index("mutex_lock(&nv_rs_kms_lock);")
        submit_pos = set_pos.index("nvdisp_win_imm_submit(")
        kms_unlock_pos = set_pos.index("mutex_unlock(&nv_rs_kms_lock);")
        owner_unlock_pos = set_pos.index("mutex_unlock(&nv_rs_modeset_owner_lock);")
        self.assertLess(owner_lock_pos, file_lock_pos)
        self.assertLess(file_lock_pos, auth_pos)
        self.assertLess(auth_pos, kms_lock_pos)
        self.assertLess(kms_lock_pos, submit_pos)
        self.assertLess(submit_pos, kms_unlock_pos)
        self.assertLess(kms_unlock_pos, owner_unlock_pos)
        self.assertIn("rc = -EPERM;", set_pos)
        self.assertIn("win_imm_ready[h]", set_pos)
        self.assertIn("NV_UDISP_WIN_IMM_OFFSET", set_pos)
        self.assertIn("nvdisp_pb_make_room(", set_pos)

        # 3. DMA pushbuffer retention on unconfirmed rollback (STATE_IN_USE / GPU_IS_LOST)
        #    and on last close when Volta FE CHNSTATUS cannot confirm DEALLOC.
        unconf_fn = extract_function(self.modeset, "static inline bool kms_rm_status_unconfirmed(")
        retire_fn = extract_function(self.modeset, "static bool kms_rm_retire_pb_handles(")
        alloc_ch_fn = extract_function(self.modeset, "static bool kms_alloc_disp_dma_channel(")
        init_fn = extract_function(self.modeset, "static void kms_init_rm_display_session(")
        close_fn = extract_function(self.modeset, "static void kms_close_device(")
        reap_fn = extract_function(self.modeset, "static void kms_reap_retained_pbs(")
        exit_fn = extract_function(self.modeset, "static void __exit nv_rs_modeset_exit(")
        self.assertIn("NV_RM_STATUS_STATE_IN_USE", unconf_fn)
        self.assertIn("NV_RM_STATUS_GPU_IS_LOST", unconf_fn)
        self.assertIn("kms_rm_status_unconfirmed(", retire_fn)
        self.assertIn("nv_rs_modeset_confirm_pb_retired(", reap_fn)
        self.assertIn("kms_pci_dma_drained(", reap_fn)
        self.assertNotIn("ioremap(", reap_fn)
        self.assertIn("kms_rm_status_unconfirmed(", alloc_ch_fn)
        self.assertIn("kms_alloc_dma_with_reclaim(", alloc_ch_fn)
        self.assertIn("kms_free_dma_with_reclaim(", alloc_ch_fn)
        self.assertIn("nv_rs_modeset_display_client_gen(", alloc_ch_fn)
        self.assertIn("kms_retain_unconfirmed_pb(", alloc_ch_fn)
        self.assertIn("window_imm_channel_class", init_fn)
        self.assertIn("NV_KMS_H_WIN_IMM_CH_BASE", init_fn)
        self.assertIn("win_imm_pb_reclaim[h]", init_fn)
        self.assertIn("win_imm_ready[h] = true", init_fn)
        self.assertIn("kms_rm_status_unconfirmed(bind_st)", init_fn)
        self.assertIn("kms_rm_status_unconfirmed(", close_fn)
        self.assertIn("nv_rs_modeset_display_client_gen(", close_fn)
        self.assertIn("NV_KMS_H_WIN_IMM_CH_BASE", close_fn)
        self.assertIn("rm_core_retired", close_fn)
        self.assertIn("rm_win_retired[i]", close_fn)
        self.assertIn("rm_win_imm_retired[i]", close_fn)
        self.assertIn("kms_rm_retire_pb_handles(", close_fn)
        self.assertIn("NV_KMS_H_WIN_IMM_PB_CTX_BASE", close_fn)
        self.assertIn("crc_busy[i]", close_fn)
        self.assertIn("crc_notifier_buf", close_fn)
        self.assertIn("kms_release_disp_dma_pb(", close_fn)
        self.assertIn("win_imm_pb[i]", close_fn)
        self.assertIn("win_imm_pb_reclaim[i]", close_fn)
        self.assertIn("NV_PDISP_FE_PAGE_BASE", close_fn)
        self.assertIn("cancel_delayed_work_sync(&nv_rs_retained_pb_work)", exit_fn)
        self.assertIn("kms_reap_retained_pbs(0, true)", exit_fn)

        # 4. CursorImm PIO: pre-check capacity + handle refusal without silent success or flip replay;
        #    cursor disable ioctl clears hw_cursor_handle_id and hw_cursor_w cache.
        commit_fn = extract_function(self.modeset, "static int kms_hw_commit_head(")
        move_cur_fn = extract_function(self.modeset, "static long nv_rs_modeset_move_cursor(")
        set_cur_fn = extract_function(self.modeset, "static long nv_rs_modeset_set_cursor_image(")
        self.assertIn("nvdisp_cursor_pio_has_room(", commit_fn)
        self.assertIn("nvdisp_cursor_pio_move(", commit_fn)
        self.assertIn("return submitted_hw ? -ETIMEDOUT : -EBUSY;", commit_fn)
        self.assertIn("nvdisp_cursor_pio_move(", move_cur_fn)
        self.assertIn("hw_cursor_handle_id = 0;", set_cur_fn)
        self.assertIn("hw_cursor_w = 0;", set_cur_fn)

        # 5. Pre-GSP Volta (is_gsp_rm == 0, display_present == 1) is never gated out in modeset or DRM.
        self.assertNotIn("is_gsp_rm", self.modeset)
        self.assertNotIn("is_gsp_rm", self.drm)
        self.assertIn("caps.generic_page_kind", self.drm)
        self.assertIn("caps.page_kind_generation", self.drm)
        self.assertIn("caps.sector_layout", self.drm)


if __name__ == "__main__":
    unittest.main()
