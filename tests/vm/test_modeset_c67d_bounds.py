"""Record C67D core usage and cursor method payloads without a display device."""

import ctypes
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd
else:
    from cc_helper import cc_cmd

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"

MOCK = r"""
#include <stdint.h>
#include <stdbool.h>
typedef uint32_t u32;
typedef uint64_t u64;
struct nv_rs_kms_device { struct { u32 core_channel_class; } caps; u32 core_pb, core_put; };
struct memory { bool is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle; };
struct nv_rs_kms_head_commit { struct memory *cursor_mem; u32 cursor_w; u32 fb_width; };
static u32 payload[0x3000 / 4];
static void nvdisp_pb_push1(u32 *pb, u32 *put, u32 method, u32 word) {
    (void)pb; (void)put;
    payload[method / 4] = word;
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
        detach = function(source, "static int kms_hw_detach_head_core(struct nv_rs_kms_device *dev, u32 head)\n{")
        commit = function(source, "static int kms_hw_commit_head(")
        # Keep the actual selection and method calls. Other methods in the commit
        # depend on the display channel and do not affect these payloads.
        calls = re.findall(r"nvdisp_pb_push1\(.*?\);", detach + "\n" + commit, re.S)
        selected = [call for call in calls if any(method in call for method in (
            "NVDISP_CORE_WIN_FMT_BOUNDS_OFF", "NVDISP_CORE_WIN_USAGE_BOUNDS_OFF",
            "NVDISP_HEAD_SET_USAGE_BOUNDS", "NVDISP_HEAD_SET_CTRL_CURSOR"))]
        self.assertEqual(len(selected), 4)
        selects = "\n".join(line for line in commit.splitlines() if "bool is_c57d_plus =" in line)
        wrapper = r"""
u32 run(unsigned int core, unsigned int width, unsigned int cursor_width, unsigned int method, unsigned int fb_width) {
    struct nv_rs_kms_device device = {{core}, 0, 0}, *dev = &device;
    struct { u32 hdisplay; } mode = {width}, *m = &mode;
    struct memory mem = {true, 0x10000, 0x1234};
    struct nv_rs_kms_head_commit commit_val = {cursor_width ? &mem : 0, cursor_width, fb_width}, *commit = &commit_val;
    u32 hbase = 0x2000, win = 0;
    (void)m;
""" + selects + "\n" + "\n".join(selected) + r"""
    if (method == 0) {
        kms_hw_push_cursor_core(dev, hbase, commit);
        method = hbase + NVDISP_HEAD_SET_CTRL_CURSOR;
    }
    return payload[method / 4];
}
"""
        disabled = "static u32 nvdisp_cursor_ctrl_disabled("
        program = "\n".join((MOCK, defines, function(source, "static inline bool nvdisp_core_is_c9_plus("),
                             function(source, "static u32 nvdisp_cursor_size_code("),
                             function(source, disabled) if disabled in source else "", cursor, wrapper))
        with tempfile.TemporaryDirectory() as tmp:
            lib = Path(tmp) / "record.so"
            subprocess.run([*cc_cmd(), "-shared", "-fPIC", "-Wall", "-Werror", "-x", "c",
                            "-", "-o", lib], input=program, text=True, check=True)
            run = ctypes.CDLL(str(lib)).run
            run.argtypes = [ctypes.c_uint32] * 5
            run.restype = ctypes.c_uint32
            for core in (0xc67d, 0xc77d):
                for width in (640, 1920, 3840, 16384):
                    for method, expected in [(0x1004, 0x0e), (0x1010, 0x10110000 | (width + 22)),
                                             (0x2030, 0x1014), (0x209c, 0xcf), (0, 0xcf)]:
                        with self.subTest(core=hex(core), width=width, method=method):
                            self.assertEqual(run(core, width, 0, method, width), expected)
                for size, index in [(32, 0), (64, 1), (128, 2), (256, 3)]:
                    with self.subTest(core=hex(core), size=size):
                        self.assertEqual(run(core, 1920, size, 0, 1920), 0x800000cf | (index << 8))
            # Stock 580 bounds the fetch by the input viewport: the framebuffer's width does not count.
            for core in (0xc67d, 0xc77d):
                for hdisplay, fb_width in [(1920, 3840), (3840, 1920), (1920, 0xffff)]:
                    with self.subTest(core=hex(core), hdisplay=hdisplay, fb_width=fb_width):
                        self.assertEqual(run(core, hdisplay, 0, 0x1010, fb_width), 0x10110000 | (hdisplay + 22))
            # Stock nvEvoGetHeadSetControlCursorValueC3(NULL) is ENABLE_DISABLE | FORMAT_A8R8G8B8 on C37D too.
            for method, expected in [(0x1004, 0x3ffff), (0x1010, 0x120000),
                                     (0x2030, 4), (0x209c, 0xcf), (0, 0xcf)]:
                self.assertEqual(run(0xc37d, 1920, 0, method, 1920), expected)



# Stock 580 nvEvo3PickOCsc0 (nvkms-evo3.c) emulated bit-exactly: float32 matrices, f32_mulAdd
# (one rounding), nvCscCoefConvertS514 = floor(x * 65536 + 2) clamped, & 0x1ffffc.
def _f32(x):
    from fractions import Fraction
    import math
    if x == 0:
        return Fraction(0)
    sign, a = (-1 if x < 0 else 1), abs(x)
    e = math.floor(math.log2(a))
    while Fraction(2) ** e > a:
        e -= 1
    while Fraction(2) ** (e + 1) <= a:
        e += 1
    q = a / Fraction(2) ** (e - 23)
    n = math.floor(q)
    r = q - n
    if r > Fraction(1, 2) or (r == Fraction(1, 2) and n % 2):
        n += 1
    return sign * n * Fraction(2) ** (e - 23)


def stock_ocsc0_words():
    from fractions import Fraction
    import math
    import struct

    def hexf(h):
        return Fraction(struct.unpack(">f", struct.pack(">I", h))[0])
    ycc709_to_rgb = [[0x3fc9930c, 0x3f800000, 0], [0xbeefadf3, 0x3f800000, 0xbe3fd1dd],
                     [0, 0x3f800000, 0x3fed844d]]
    rgb_to_ycc709 = [[0x3f000000, 0xbee88659, 0xbd3bcd36], [0x3e59b3d0, 0x3f371759, 0x3d93dd98],
                     [0xbdeaa3ad, 0xbec55715, 0x3f000000]]
    sat = [[1, 0, 0], [0, 1, 0], [0, 0, 1]]  # satCos = 1024 / 1024 (default DVC)

    def mul(a, b):
        c = [[Fraction(0)] * 4 for _ in range(3)]
        for i in range(3):
            for j in range(4):
                for k in range(3):
                    c[i][j] = _f32(Fraction(a[i][k]) * b[k][j] + c[i][j])
        return c
    m = [[Fraction(int(i == j)) for j in range(4)] for i in range(3)]
    m = mul([[hexf(v) for v in r] for r in rgb_to_ycc709], m)
    m = mul(sat, m)
    m = mul([[hexf(v) for v in r] for r in ycc709_to_rgb], m)
    half_lsb = _f32(Fraction(1, 2) / 1024)
    for i in range(3):  # output rounding fix (tf NONE, no client OLUT)
        m[i][3] = _f32(m[i][3] + half_lsb)

    def s514(x):
        y = math.floor(_f32(x * 65536 + 2))
        return max(-0x100000, min(0xfffff, y)) & 0x1ffffc
    return [s514(m[i][j]) for i in range(3) for j in range(4)]


RECORDER = r"""
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
struct nv_rs_kms_device { struct { u32 core_channel_class; } caps; u32 core_pb, core_put; };
struct memory { bool is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle; };
struct nv_rs_kms_head_commit { struct memory *cursor_mem; u32 cursor_w; };
u32 log_m[64], log_v[64], log_n;
static void nvdisp_pb_push1(u32 *pb, u32 *put, u32 method, u32 word) {
    (void)pb; (void)put;
    log_m[log_n] = method; log_v[log_n++] = word;
}
static int fls(unsigned int x) { return x ? 32 - __builtin_clz(x) : 0; }
"""


class ColourPipelineTests(unittest.TestCase):
    """Head/Window colour and cursor methods pinned to the stock 580 DRM flip and head setup."""

    @classmethod
    def setUpClass(cls):
        cls.src = SOURCE.read_text()
        defines = "\n".join(line for line in cls.src.splitlines()
                            if line.startswith(("#define NVDISP_", "#define NV_KMS_H_", "#define NV0073_OR_")))
        start = cls.src.index("static const u32 nvdisp_ocsc0_identity_rounded[12]")
        table = cls.src[start:cls.src.index("};", start) + 2]
        program = "\n".join((
            RECORDER, defines, table,
            function(cls.src, "static inline bool nvdisp_core_is_c9_plus("),
            function(cls.src, "static u32 nvdisp_cursor_size_code("),
            function(cls.src, "static u32 nvdisp_cursor_ctrl_disabled("),
            function(cls.src, "static void kms_hw_push_cursor_core("),
            function(cls.src, "static void kms_hw_push_output_lut_core("),
            function(cls.src, "static void kms_hw_push_output_lut_off_core("),
            function(cls.src, "static void nvdisp_fill_identity_lut("),
            function(cls.src, "static u32 nvdisp_dither_control("),
            r"""
void out_lut_off(u32 core, u32 hbase) { struct nv_rs_kms_device d = {{core}, 0, 0}; log_n = 0; kms_hw_push_output_lut_off_core(&d, hbase); }
void out_lut(u32 hbase) { struct nv_rs_kms_device d = {{0xc77d}, 0, 0}; log_n = 0; kms_hw_push_output_lut_core(&d, hbase); }
void cursor(u32 core, u32 w, u32 ctx) {
    struct nv_rs_kms_device d = {{core}, 0, 0};
    struct memory m = {false, 0, ctx};
    struct nv_rs_kms_head_commit c = {w ? &m : 0, w};
    log_n = 0; kms_hw_push_cursor_core(&d, 0x2000, &c);
}
void cursor9(u32 w, int vid, u64 off) {
    struct nv_rs_kms_device d = {{0xc97d}, 0, 0};
    struct memory m = {vid != 0, off, 0x1234};
    struct nv_rs_kms_head_commit c = {w ? &m : 0, w};
    log_n = 0; kms_hw_push_cursor_core(&d, 0x2000, &c);
}
void fill(u16 *lut) { nvdisp_fill_identity_lut(lut); }
u32 dither(u32 t, u32 a, u32 dp, u32 bpc) { return nvdisp_dither_control(t, a, dp != 0, bpc); }
""",
        ))
        cls.tmp = tempfile.TemporaryDirectory()
        lib = Path(cls.tmp.name) / "colour.so"
        subprocess.run([*cc_cmd(), "-shared", "-fPIC", "-Wall", "-Werror", "-x", "c", "-", "-o", lib],
                       input=program, text=True, check=True)
        cls.lib = ctypes.CDLL(str(lib))
        cls.lib.dither.restype = ctypes.c_uint32
        cls.lib.cursor9.argtypes = (ctypes.c_uint32, ctypes.c_int, ctypes.c_uint64)

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def log(self):
        n = ctypes.c_uint32.in_dll(self.lib, "log_n").value
        m = (ctypes.c_uint32 * 64).in_dll(self.lib, "log_m")
        v = (ctypes.c_uint32 * 64).in_dll(self.lib, "log_v")
        return [(m[i], v[i]) for i in range(n)]

    def define(self, name):
        return int(re.search(rf"#define {name}\s+(0x[0-9a-fA-F]+|\d+)U", self.src).group(1), 0)

    def test_output_lut_sequence_matches_evosetoutputlutc5(self):
        words = stock_ocsc0_words()
        self.assertEqual(words, [0x10000, 0, 0, 0x20, 0, 0x10000, 0, 0x20, 0, 0, 0x10000, 0x20])
        self.lib.out_lut(0x2400)
        lut_ctx = self.define("NV_KMS_H_LUT_CTX")
        want = [(0x2400 + 0x244 + 4 * i, w) for i, w in enumerate(words)]
        want += [(0x2400 + 0x280, 0x00040508), (0x2400 + 0x288, lut_ctx),
                 (0x2400 + 0x28c, 0x2100 >> 8), (0x2400 + 0x284, 0xffffffff), (0x2400 + 0x240, 1)]
        self.assertEqual(self.log(), want)

    def test_no_lut_sequence_matches_stock_bypass_output_lut(self):
        self.assertEqual(self.define("NVDISP_OLUT_CONTROL_BYPASS"), 1 | (2 << 2) | (1029 << 8))
        for core in (0xc57d, 0xc67d, 0xc77d):
            with self.subTest(core=hex(core)):
                self.lib.out_lut_off(core, 0x2400)
                self.assertEqual(self.log(), [(0x2640, 0), (0x2680, 0x00040509), (0x2688, 0),
                                              (0x268c, 0x21), (0x2684, 0xffffffff)])
        # EvoSetOutputLutC9 bypass: same OLUT_CONTROL, then SURFACE_ADDRESS_HI/LO_OLUT 0 (clc97d.h 0x2158/0x215c).
        self.lib.out_lut_off(0xc97d, 0x2800)
        self.assertEqual(self.log(), [(0x2a40, 0), (0x2a80, 0x00040509), (0x2958, 0), (0x295c, 0),
                                      (0x2a84, 0xffffffff)])

    def test_lut_control_is_direct10_1029_entries_no_interpolation(self):
        ctrl = self.define("NVDISP_LUT_CONTROL_DIRECT10")
        # INTERPOLATE 0:0 = 0, MIRROR 1:1 = 0, MODE 3:2 = DIRECT10 (2), SIZE 18:8 = 4 + 1025.
        self.assertEqual(ctrl, (2 << 2) | (1029 << 8))
        self.assertEqual(self.define("NVDISP_LUT_OUTPUT_OFFSET"), 0x2100)  # align(1029 * 8, 0x100)
        # sizeof(NVEvoLutDataRec) is padded to its 0x100 alignment, then rounded up to 64.
        self.assertEqual(self.define("NVDISP_LUT_BYTES"), (((0x2100 + 1029 * 8 + 0xff) & ~0xff) + 63) & ~63)

    def test_identity_lut_contents_match_stock(self):
        import struct
        size = self.define("NVDISP_LUT_BYTES")
        buf = (ctypes.c_uint16 * (size // 2))(*([0xdead] * (size // 2)))
        self.lib.fill(buf)
        base, out = list(buf[:1029 * 4]), list(buf[0x2100 // 2:0x2100 // 2 + 1029 * 4])
        for name, lut, value in (("base", base, lambda i: struct.unpack("<H", struct.pack("<e", i / 1024))[0]),
                                 ("output", out, lambda i: i << 6)):
            with self.subTest(lut=name):
                self.assertEqual(lut[:16], [0] * 16)  # VSS header entries untouched
                for i in range(1024):
                    self.assertEqual(lut[(4 + i) * 4:(4 + i) * 4 + 3], [value(i)] * 3, i)
                self.assertEqual(lut[(4 + 1024) * 4:(4 + 1025) * 4], lut[(4 + 1023) * 4:(4 + 1024) * 4])
        self.assertEqual(base[(4 + 1) * 4], 0x1400)  # fp16(1 / 1024)
        self.assertEqual(base[(4 + 1023) * 4], 0x3bfe)

    def test_dither_follows_nvchoosedithering_and_evosetditherc3(self):
        off, b6, b8, b10 = 3, 0, 1, 2
        dyn_err, static_err, dyn2, static2, temporal, unknown = 0, 1, 2, 3, 4, 0xffffffff
        cases = [
            # (rm type, rm algo, uses DP, bpc) -> HEAD_SET_DITHER_CONTROL
            ((off, unknown, 0, 8), 0x200),    # RM says off: DISABLE | MODE DYNAMIC_2X2
            ((b8, dyn_err, 0, 8), 0x211),     # ENABLE | TO_8_BITS | DYNAMIC_2X2 (ERR_ACC has no mode)
            ((b8, static_err, 0, 10), 0x211),
            ((b6, temporal, 0, 8), 0x401),
            ((b8, static2, 0, 8), 0x311),
            ((b10, dyn2, 0, 10), 0x200),      # 10-bit type has no depth: written as DISABLE
            ((off, unknown, 1, 8), 0x211),    # DP at <= 8 bpc always dithers
            ((off, unknown, 1, 6), 0x201),
            ((off, temporal, 1, 10), 0x200),
            ((b8, temporal, 1, 10), 0x411),
        ]
        for args, want in cases:
            with self.subTest(args=args):
                self.assertEqual(self.lib.dither(*args), want)

    def test_cursor_sequence_matches_evosetcursorimagec3(self):
        for core in (0xc57d, 0xc67d, 0xc77d):
            for w, ctx, ctrl in ((64, 0x1234, 0x800001cf), (0, 0, 0xcf), (64, 0, 0xcf)):
                with self.subTest(core=hex(core), w=w, ctx=ctx):
                    self.lib.cursor(core, w, ctx)
                    h = ctx if w else 0
                    self.assertEqual(self.log(), [(0x2098, 0), (0x2088, h), (0x208c, h), (0x2090, 0),
                                                  (0x2094, 0), (0x209c, ctrl), (0x20a0, 0x72ff)])

    def test_c9_cursor_programs_vram_address_only_for_vidmem(self):
        hi, lo = self.define("NVDISP_HEAD_SET_CUR_ADDR_HI"), self.define("NVDISP_HEAD_SET_CUR_ADDR_LO")
        self.lib.cursor9(64, 1, 0x1_2345_6780)
        self.assertEqual(self.log(), [(0x2000 + hi, 1), (0x2000 + lo, 0x23456785), (0x2098, 0),
                                      (0x209c, 0x800001cf), (0x20a0, 0x72ff)])
        for w, vid, off in ((64, 0, 0x1000), (64, 1, 0), (0, 1, 0x1000)):
            with self.subTest(w=w, vid=vid, off=off):
                self.lib.cursor9(w, vid, off)
                self.assertEqual(self.log(), [(0x209c, 0xcf), (0x20a0, 0x72ff)])

    def test_window_flip_binds_the_ilut_and_programs_composition_c3(self):
        c = function(self.src, "static int kms_hw_commit_head(")
        arm = c[c.index("window_channel_class >= 0xc57eU && !lut_ready"):c.index("u32 fi;")]
        self.assertIn("NVDISP_WIN_SET_COMP_CTRL, 0x00010000U", arm[:arm.index("} else {")])
        lut = arm[arm.index("} else {"):]
        self.assertRegex(lut, r"if \(!fp16\)\s*nvdisp_pb_push1\([^;]*NVDISP_WIN_SET_ILUT_CONTROL,\s*NVDISP_LUT_CONTROL_DIRECT10\);")
        self.assertRegex(lut, r"NVDISP_WIN_SET_CTX_DMA_ILUT,\s*fp16 \? 0U : NV_KMS_H_LUT_CTX\);")
        self.assertIn("NVDISP_WIN_SET_OFFSET_ILUT, 0U);", lut)
        self.assertEqual(re.findall(r"NVDISP_WIN_SET_COMP_(CTRL|ALPHA|FACTOR), (0x[0-9a-f]+)U", lut),
                         [("CTRL", "0x00000080"), ("ALPHA", "0x00000000"), ("FACTOR", "0x00000011")])
        self.assertLess(lut.index("NVDISP_WIN_SET_OFFSET_ILUT"), lut.index("NVDISP_WIN_SET_COMP_CTRL"))
        for off, name in ((0x440, "ILUT_CONTROL"), (0x444, "CTX_DMA_ILUT"), (0x448, "OFFSET_ILUT")):
            self.assertEqual(self.define(f"NVDISP_WIN_SET_{name}"), off)

    def test_window_composition_unbinds_the_ilut_before_bypass(self):
        # Stock flip with bypassComposition: SetILUTSurfaceAddress(NULL, 0), then BYPASS.
        c = function(self.src, "static int kms_hw_commit_head(")
        start = c.index("if (dev->caps.window_channel_class >= 0xc57eU && !lut_ready)")
        body = c[start:c.rindex("if (dev->caps.window_channel_class >= 0xc57eU)", start, c.index("u32 fi;", start))]
        names = sorted(set(re.findall(r"\bNVDISP_\w+", body)))
        defs = "\n".join(f"#define {n} {self.define(n):#x}U" for n in names)
        harness = """
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
typedef unsigned int u32;
%s
#define NV_KMS_H_LUT_CTX 0x777U
#define NV_DRM_FMT_ABGR16161616F 1U
#define NV_DRM_FMT_XBGR16161616F 2U
#define nvdisp_pb_push1(pb, put, m, d) ((void)(pb), (void)(put), (void)printf("%%x %%x\\n", (m), (d)))
struct dev { struct { u32 window_channel_class; } caps; int win_pb[1]; u32 win_put[1]; };
int main(int argc, char **argv) {
    struct dev d = { .caps = { (u32)strtoul(argv[1], 0, 16) } }, *dev = &d;
    const bool lut_ready = argv[2][0] == '1';
    struct { u32 fb_format; } c = { (u32)atoi(argv[3]) }, *commit = &c;
    int head = 0;
    (void)argc; (void)commit;
    %s
    return 0;
}
""" % (defs, body)
        c3 = [(0x2ec, 0x80), (0x2f0, 0), (0x2f4, 0x11)]
        cases = {
            ("c67e", "0", "0"): [(0x444, 0), (0x448, 0), (0x2ec, 0x10000)],
            ("c57e", "0", "1"): [(0x444, 0), (0x448, 0), (0x2ec, 0x10000)],
            ("c97e", "0", "0"): [(0x688, 0), (0x68c, 0), (0x2ec, 0x10000)],
            ("c67e", "1", "0"): [(0x440, 0x40508), (0x444, 0x777), (0x448, 0)] + c3,
            ("c67e", "1", "1"): [(0x444, 0), (0x448, 0)] + c3,
            ("c37e", "0", "0"): c3,
        }
        with tempfile.TemporaryDirectory() as tmp:
            exe = str(Path(tmp) / "comp")
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", exe],
                           input=harness, text=True, check=True)
            for args, want in cases.items():
                with self.subTest(args=args):
                    out = subprocess.run([exe, *args], capture_output=True, text=True, check=True).stdout
                    self.assertEqual([tuple(int(x, 16) for x in l.split()) for l in out.splitlines()], want)

    def test_head_method_bases_follow_the_class_stride(self):
        # C97D+ heads are 0x800 apart: no head base may be built with a fixed 0x400 stride.
        self.assertIsNone(re.search(r"0x2000U \+ [^;]*\* 0x400U", self.src))
        self.assertIsNone(re.search(r"NVDISP_CORE_HEAD_BASE \+ [^;]*\* 0x400U", self.src))
        self.assertIn("u32 head_stride = nvdisp_core_is_c9_plus(kms_dev) ? 0x800U : 0x400U;", self.src)
        self.assertIn("NVDISP_CORE_HEAD_BASE + req[2] * head_stride, &c);", self.src)

    def test_head_modeset_uses_output_lut_only_with_a_lut_surface(self):
        c = function(self.src, "static int kms_hw_commit_head(")
        self.assertRegex(c, r"if \(lut_ready\) \{\s*kms_hw_push_output_lut_core\(dev, hbase\);"
                            r"\s*hs->hw_olut_on = true;\s*olut_used = true;\s*\} else \{\s*kms_hw_push_output_lut_off_core\(dev, hbase\);")
        self.assertIn("needs_modeset = kms_head_needs_modeset(lut_ready, hs, commit, have_surface);", c)
        self.assertRegex(c, r"hs->hw_active = true;\s*hs->hw_olut_on = olut_used;")
        self.assertIn("nvdisp_dither_control(dither_type, dither_algo,", c)
        # Stock 580 writes HEAD_SET_DITHER_CONTROL once per head per update (_nv000313kms on CA7D),
        # from the link depth: no second, class-specific write that would override it.
        self.assertEqual(c.count("hbase + NVDISP_HEAD_SET_DITHER_CONTROL"), 1)
        self.assertNotIn("hbase + 0x18U", c)
        self.assertIn("is_10bpc ? 10U : 8U));", c)
        alloc = function(self.src, "static void kms_alloc_identity_lut(")
        self.assertIn("nvdisp_core_is_c9_plus(dev)", alloc)
        # The VRAM token is owned by the device before the RM registration is attempted: no free after it.
        reg = alloc.index("dev->identity_lut_vram_token = va.token;")
        self.assertNotIn("nv_rs_modeset_vram_free", alloc[reg:alloc.index("free_vram:")])
        self.assertLess(reg, alloc.index("nv_rs_modeset_gsp_register_mem("))


LIFECYCLE = r"""
#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define GFP_KERNEL 0
#define EIO 5
#define ENOMEM 12
#define NV_RS_KMS_MAX_HEADS 4
#define pr_warn(...) (warns++)
#define wmb() ((void)0)
#define mutex_lock(m) (locked++)
#define mutex_unlock(m) (locked--)
#define down_read(s) ((void)0)
#define up_read(s) ((void)0)
#define list_for_each_entry(pos, head, member) \
    for (u32 _i = 0; _i < 2U && ((pos) = &devs[_i], 1); _i++)
struct nv_rs_modeset_vram_alloc { u64 vram_offset, bar1_phys, size, token; };
#define NV_FOURCC(a, b, c, d) ((u32)(a) | ((u32)(b) << 8) | ((u32)(c) << 16) | ((u32)(d) << 24))
struct nv_rs_kms_mode_timings { u32 hdisplay, vdisplay; };
struct nv_rs_kms_head_state {
    bool hw_active, hw_detach_pending, hw_olut_on; u32 hw_dpy_id, hw_fb_format;
    struct nv_rs_kms_mode_timings hw_mode;
};
struct nv_rs_kms_head_commit { u32 dpy_id, fb_width, fb_format; struct nv_rs_kms_mode_timings mode; };
struct nv_rs_kms_device {
    u32 gpu_id, refcount; struct { u32 core_channel_class; } caps;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    u64 identity_lut_vram_token, identity_lut_vram_offset; bool identity_lut_bound, identity_lut_ready, gpu_removed;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
};
struct nv_rs_kms_device devs[2];
int nv_rs_kms_devices, nv_rs_kms_lock, nv_rs_drm_lifecycle_rwsem;
int fail_at, calls, warns, locked, freed, drm_resumed, map_ok = 1;
u64 freed_token, last_bar1_off;
u16 vram[0x4200 / 2];
static struct { void (*gpu_resume)(u32); } nv_rs_drm_cbs;
static bool nv_rs_drm_cbs_set;
static int step(void) { return ++calls == fail_at; }
int seen_ready = -1; u16 seen_word;
static void drm_resume(u32 id) { (void)id; drm_resumed++; seen_ready = devs[0].identity_lut_ready; seen_word = vram[(4 + 1) * 4]; }
static int fls(unsigned int x) { return x ? 32 - __builtin_clz(x) : 0; }
static bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *d) { return d->caps.core_channel_class >= 0xc97dU; }
static int nv_rs_modeset_vram_alloc(u32 g, u64 sz, u64 al, u32 fl, struct nv_rs_modeset_vram_alloc *va) {
    (void)g; (void)al; (void)fl;
    if (step()) return -1;
    va->vram_offset = 0x700000; va->size = sz; va->token = 0x77; return 0;
}
static int nv_rs_modeset_vram_bar1_info(u32 g, u64 off, u64 sz, u64 *bar1) {
    (void)g; (void)sz; last_bar1_off = off;
    if (step()) return -1;
    *bar1 = 0xd0000000ULL; return 0;
}
static void *kmalloc(size_t n, int f) { (void)f; return step() ? NULL : malloc(n); }
static void kfree(void *p) { free(p); }
static void *ioremap_wc(u64 a, size_t n) { (void)a; (void)n; return step() ? NULL : (void *)vram; }
static void iounmap(void *p) { (void)p; }
static void memcpy_toio(void *d, const void *s, size_t n) { memcpy(d, s, n); }
static void nv_rs_modeset_vram_free(u32 g, u64 t) { (void)g; freed++; freed_token = t; }
static int nv_rs_modeset_gsp_register_mem(u32 g, u32 c, u32 p, u32 h, u32 cls, u64 o, u64 sz, u32 a, u32 b) {
    (void)g; (void)c; (void)p; (void)h; (void)cls; (void)o; (void)sz; (void)a; (void)b; return step();
}
static int nv_rs_modeset_gsp_alloc_ctxdma(u32 g, u32 c, u32 d, u32 s, u32 h, u32 m, u32 f, u64 o, u64 l) {
    (void)g; (void)c; (void)d; (void)s; (void)h; (void)m; (void)f; (void)o; (void)l; return step();
}
static int nv_rs_modeset_gsp_bind_ctxdma(u32 g, u32 c, u32 ch, u32 h) { (void)g; (void)c; (void)ch; (void)h; return step(); }
"""


class LutLifecycleTests(unittest.TestCase):
    """Executes kms_alloc_identity_lut's failure arms and the resume refill against mocks."""

    @classmethod
    def setUpClass(cls):
        src = SOURCE.read_text()
        defines = "\n".join(line for line in src.splitlines()
                            if line.startswith(("#define NVDISP_LUT_", "#define NV_KMS_H_", "#define NV_DRM_FMT_")))
        program = "\n".join((
            LIFECYCLE, defines,
            function(src, "static bool nvdisp_fourcc_is_10bpc("),
            function(src, "static bool kms_head_needs_modeset("),
            function(src, "static void nvdisp_fill_identity_lut("),
            function(src, "static int kms_upload_identity_lut(u32 gpu_id, u64 vram_offset)\n{"),
            function(src, "static void kms_alloc_identity_lut("),
            function(src, "static void nv_rs_ms_cb_resume("),
            r"""
void reset(int fail, u32 core) {
    memset(devs, 0, sizeof(devs)); memset(vram, 0, sizeof(vram));
    fail_at = fail; calls = warns = freed = drm_resumed = 0; freed_token = 0; seen_ready = -1; seen_word = 0;
    devs[0].gpu_id = 1; devs[0].refcount = 1; devs[0].caps.core_channel_class = core;
    devs[0].win_ready[0] = devs[0].win_ready[2] = true;
}
void alloc(void) { kms_alloc_identity_lut(&devs[0], 0xc1, 3); }
void resume(u32 gpu) { nv_rs_drm_cbs.gpu_resume = drm_resume; nv_rs_drm_cbs_set = true; nv_rs_ms_cb_resume(gpu); }
int ready(void) { return devs[0].identity_lut_ready; }
void mark_removed(void) { devs[0].gpu_removed = true; }
u64 token(void) { return devs[0].identity_lut_vram_token; }
u16 word(u32 i) { return vram[i]; }
/* Head 0 as a confirmed modeset left it (1920x1080, 8 bpc); olut says whether it read the LUT. */
int needs_modeset_fb(bool olut, bool have_surface) {
    /* a commit without a surface names no format */
    struct nv_rs_kms_head_commit c = { .dpy_id = 0x100, .fb_width = 1920, .fb_format = have_surface ? 0 : NV_DRM_FMT_XBGR2101010,
                                       .mode = {1920, 1080} };
    struct nv_rs_kms_head_state *hs = &devs[0].heads[0];
    hs->hw_active = true; hs->hw_detach_pending = false; hs->hw_olut_on = olut;
    hs->hw_dpy_id = 0x100; hs->hw_fb_format = 0; hs->hw_mode = c.mode;
    return kms_head_needs_modeset(devs[0].identity_lut_ready, hs, &c, have_surface);
}
int needs_modeset(bool olut) { return needs_modeset_fb(olut, true); }
""",
        ))
        cls.tmp = tempfile.TemporaryDirectory()
        lib = Path(cls.tmp.name) / "lifecycle.so"
        subprocess.run([*cc_cmd(), "-shared", "-fPIC", "-Wall", "-Werror", "-Wno-unused-function",
                        "-x", "c", "-", "-o", lib], input=program, text=True, check=True)
        cls.lib = ctypes.CDLL(str(lib))
        cls.lib.token.restype = ctypes.c_uint64
        cls.lib.word.restype = ctypes.c_uint16

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def var(self, name, ty=ctypes.c_int):
        return ty.in_dll(self.lib, name).value

    def test_success_owns_token_and_fills_the_surface(self):
        self.lib.reset(0, 0xc67d)
        self.lib.alloc()
        # alloc, bar1, kmalloc, ioremap, register, ctxdma, bind core, bind windows 0 and 2.
        self.assertEqual(self.var("calls"), 9)
        self.assertTrue(self.lib.ready())
        self.assertEqual(self.lib.token(), 0x77)
        self.assertEqual(self.var("freed"), 0)
        self.assertEqual(self.lib.word((4 + 1) * 4), 0x1400)

    def test_failure_arms_free_vram_only_before_registration(self):
        # Steps 1-4 fail before the memory is handed to RM; 5 (registration) to 9 may leave RM
        # describing it, so the device keeps the token for kms_close_device.
        for fail in range(1, 10):
            with self.subTest(fail_at=fail):
                self.lib.reset(fail, 0xc67d)
                self.lib.alloc()
                self.assertFalse(self.lib.ready())
                if fail == 1:
                    self.assertEqual((self.var("freed"), self.lib.token()), (0, 0))
                elif fail <= 4:
                    self.assertEqual(self.var("freed"), 1)
                    self.assertEqual(self.var("freed_token", ctypes.c_uint64), 0x77)
                    self.assertEqual(self.lib.token(), 0)
                else:
                    self.assertEqual(self.var("freed"), 0)
                    self.assertEqual(self.lib.token(), 0x77)

    def test_no_surface_before_c57d_or_on_c9(self):
        for core in (0xc37d, 0xc97d):
            with self.subTest(core=hex(core)):
                self.lib.reset(0, core)
                self.lib.alloc()
                self.assertEqual((self.var("calls"), self.lib.ready()), (0, 0))

    def test_resume_refills_the_lut_before_drm_resumes(self):
        self.lib.reset(0, 0xc67d)
        self.lib.alloc()
        ctypes.memset(ctypes.addressof(self.var_array()), 0, 0x4200)
        self.lib.resume(1)
        self.assertEqual(self.lib.word((4 + 1) * 4), 0x1400)
        self.assertEqual(self.var("last_bar1_off", ctypes.c_uint64), 0x700000)
        self.assertTrue(self.lib.ready())
        self.assertEqual((self.var("drm_resumed"), self.var("locked")), (1, 0))
        # DRM's callback already sees the refilled LUT.
        self.assertEqual((self.var("seen_ready"), self.var("seen_word", ctypes.c_uint16)), (1, 0x1400))
        # Another GPU's resume leaves this surface alone.
        ctypes.memset(ctypes.addressof(self.var_array()), 0, 0x4200)
        self.lib.resume(2)
        self.assertEqual(self.lib.word((4 + 1) * 4), 0)

    def test_failed_refill_drops_the_lut_path_and_keeps_the_token(self):
        self.lib.reset(0, 0xc67d)
        self.lib.alloc()
        ctypes.c_int.in_dll(self.lib, "fail_at").value = self.var("calls") + 1
        self.lib.resume(1)
        self.assertFalse(self.lib.ready())
        self.assertEqual((self.var("warns"), self.var("freed"), self.lib.token()), (1, 0, 0x77))
        self.assertEqual(self.var("drm_resumed"), 1)
        # ...and on failure already sees the LUT path dropped.
        self.assertEqual(self.var("seen_ready"), 0)

    def test_failed_refill_forces_a_full_modeset_on_a_head_that_read_the_lut(self):
        self.lib.reset(0, 0xc67d)
        self.lib.alloc()
        # Steady state: an unchanged commit flips without a modeset, LUT or not.
        self.assertEqual((self.lib.needs_modeset(True), self.lib.needs_modeset(False)), (0, 1))
        # The same with the window off: the LUT path counts without a surface, the depth does not.
        self.assertEqual((self.lib.needs_modeset_fb(True, False), self.lib.needs_modeset_fb(False, False)), (0, 1))
        ctypes.c_int.in_dll(self.lib, "fail_at").value = self.var("calls") + 1
        self.lib.resume(1)
        self.assertFalse(self.lib.ready())
        # The head still latched to the dropped LUT is reprogrammed; one on the no-LUT path is not.
        self.assertEqual((self.lib.needs_modeset(True), self.lib.needs_modeset(False)), (1, 0))
        self.assertEqual((self.lib.needs_modeset_fb(True, False), self.lib.needs_modeset_fb(False, False)), (1, 0))

    def test_next_resume_retries_a_failed_refill(self):
        self.lib.reset(0, 0xc67d)
        self.lib.alloc()
        fail_at = ctypes.c_int.in_dll(self.lib, "fail_at")
        fail_at.value = self.var("calls") + 1
        self.lib.resume(1)
        self.assertFalse(self.lib.ready())
        fail_at.value = 0
        ctypes.memset(ctypes.addressof(self.var_array()), 0, 0x4200)
        self.lib.resume(1)
        self.assertTrue(self.lib.ready())
        self.assertEqual(self.lib.word((4 + 1) * 4), 0x1400)
        # The head set up without the LUT in between is reprogrammed before it takes a LUT flip.
        self.assertEqual((self.lib.needs_modeset(True), self.lib.needs_modeset(False)), (0, 1))

    def test_resume_never_enables_a_partly_bound_lut(self):
        for fail in range(5, 10):
            with self.subTest(fail_at=fail):
                self.lib.reset(fail, 0xc67d)
                self.lib.alloc()
                self.lib.resume(1)
                self.assertFalse(self.lib.ready())
                self.assertEqual(self.var("last_bar1_off", ctypes.c_uint64), 0x700000)

    def test_resume_skips_a_removed_gpu_session(self):
        self.lib.reset(0, 0xc67d)
        self.lib.alloc()
        self.lib.mark_removed()
        ctypes.memset(ctypes.addressof(self.var_array()), 0, 0x4200)
        self.lib.resume(1)
        self.assertEqual(self.lib.word((4 + 1) * 4), 0)
        self.assertTrue(self.lib.ready())

    def var_array(self):
        return (ctypes.c_uint16 * (0x4200 // 2)).in_dll(self.lib, "vram")


if __name__ == "__main__":
    unittest.main()
