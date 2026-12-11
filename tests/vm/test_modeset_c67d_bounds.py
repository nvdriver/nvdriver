"""Record C67D core usage and cursor method payloads without a display device."""

import ctypes
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"

MOCK = r"""
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
struct nv_rs_kms_device { struct { u32 core_channel_class; } caps; u32 core_pb, core_put; };
struct memory { bool is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle; };
struct nv_rs_kms_head_commit { struct memory *cursor_mem; u32 cursor_w; u32 fb_width; };
static u32 payload[0x3000 / 4], packet[32], count;
static void nvdisp_pb_push1(u32 *pb, u32 *put, u32 method, u32 word) {
    (void)pb; (void)put;
    payload[method / 4] = word;
    packet[count++] = method;
    packet[count++] = word;
}
"""


def function(source, prefix):
    start = source.rindex(prefix)  # last: skip forward declarations
    return source[start:source.index("\n}", start) + 2]


class CoreBoundsTests(unittest.TestCase):
    def test_recorded_method_payloads(self):
        source = SOURCE.read_text()
        defines = "\n".join(line for line in source.splitlines() if line.startswith("#define NVDISP_"))
        cursor = function(source, "static void kms_hw_push_cursor_core(")
        commit = function(source, "static int kms_hw_commit_head(")
        # Keep the actual selection and method calls. Other methods in the commit
        # depend on the display channel and do not affect these payloads.
        calls = re.findall(r"nvdisp_pb_push1\(.*?\);", commit, re.S)
        selected = [call for call in calls if any(method in call for method in (
            "NVDISP_CORE_WIN_FMT_BOUNDS_OFF", "NVDISP_CORE_WIN_USAGE_BOUNDS_OFF",
            "NVDISP_HEAD_SET_USAGE_BOUNDS", "NVDISP_HEAD_SET_CTRL_CURSOR"))]
        self.assertEqual(len(selected), 4)
        selects = "\n".join(line for line in commit.splitlines()
                            if "bool is_c67d_plus =" in line or "u32 max_px =" in line)
        wrapper = r"""
u32 run(unsigned int core, unsigned int width, unsigned int cursor_width, unsigned int method) {
    struct nv_rs_kms_device device = {{core}, 0, 0}, *dev = &device;
    struct { u32 hdisplay; } mode = {width}, *m = &mode;
    struct memory mem = {true, 0x10000, 0x1234};
    struct nv_rs_kms_head_commit commit_val = {cursor_width ? &mem : 0, cursor_width, width}, *commit = &commit_val;
    u32 hbase = 0x2000, win = 0;
    (void)m;
    count = 0;
    memset(payload, 0, sizeof(payload));
""" + selects + "\n" + "\n".join(selected) + r"""
    if (method == 0) {
        kms_hw_push_cursor_core(dev, hbase, commit);
        method = hbase + NVDISP_HEAD_SET_CTRL_CURSOR;
    }
    return payload[method / 4];
}

const u32 *cursor_packet(unsigned int width, u32 ctx) {
    struct nv_rs_kms_device dev = {{0xc77d}, 0, 0};
    struct memory mem = {true, 0x10000, ctx};
    struct nv_rs_kms_head_commit commit = {width ? &mem : 0, width};
    count = 0;
    kms_hw_push_cursor_core(&dev, 0x2400, &commit);
    packet[count] = 0;
    return packet;
}
"""
        disabled = "static u32 nvdisp_cursor_ctrl_disabled("
        program = "\n".join((MOCK, defines, function(source, "static u32 nvdisp_cursor_size_code("),
                             function(source, disabled) if disabled in source else "", cursor, wrapper))
        with tempfile.TemporaryDirectory() as tmp:
            lib = Path(tmp) / "record.so"
            subprocess.run(["cc", "-shared", "-fPIC", "-Wall", "-Werror", "-x", "c",
                            "-", "-o", lib], input=program, text=True, check=True)
            record = ctypes.CDLL(str(lib))
            run = record.run
            run.argtypes = [ctypes.c_uint32] * 4
            run.restype = ctypes.c_uint32
            for core in (0xc67d, 0xc77d):
                for width in (640, 1920, 3840, 16384):
                    for method, expected in [(0x1004, 0x0e), (0x1010, 0x10110000 | (width + 22)),
                                             (0x2030, 0x1014), (0x209c, 0xcf), (0, 0xcf)]:
                        with self.subTest(core=hex(core), width=width, method=method):
                            self.assertEqual(run(core, width, 0, method), expected)
                for size, index in [(32, 0), (64, 1), (128, 2), (256, 3)]:
                    with self.subTest(core=hex(core), size=size):
                        self.assertEqual(run(core, 1920, size, 0), 0x800000cf | (index << 8))
            cursor_packet = record.cursor_packet
            cursor_packet.argtypes = [ctypes.c_uint32] * 2
            cursor_packet.restype = ctypes.POINTER(ctypes.c_uint32)
            for width, ctx in [(64, 0x1234), (0, 0x1234), (64, 0)]:
                active = ctx if width else 0
                self.assertEqual(cursor_packet(width, ctx)[:15], [
                    0x2498, 0, 0x2488, active, 0x248c, active,
                    0x2490, 0, 0x2494, 0, 0x249c, 0x800001cf if active else 0xcf,
                    0x24a0, 0x72ff if active else 0x02ff, 0,
                ])
            for method, expected in [(0x1004, 0x3ffff), (0x1010, 0x120000),
                                     (0x2030, 4), (0x209c, 0), (0, 0)]:
                self.assertEqual(run(0xc37d, 1920, 0, method), expected)


if __name__ == "__main__":
    unittest.main()
