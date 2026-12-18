#!/usr/bin/env python3
"""Host test: nv_rs_kms_lut.h reproduces stock 580's LUT/CSC conversions bit for bit.

- nv_rs_lut_unorm16_to_fp16(c) must equal softfloat f32_to_f16(f32_div(c, 65535.0f)) with
  round-to-nearest-even (stock nvUnormToFp16, used by nvEvoFillLUTSurfaceC5 for DEGAMMA_LUT).
  numpy's float32 division and float32 -> float16 cast are IEEE round-to-nearest-even, so they
  are the oracle, for all 65536 inputs.
- nv_rs_lut_unorm10_to_fp16(i) must equal float16(i / 1024) for i < 1024 (nvUnorm10ToFp16).
- nv_rs_lut_unorm16_to_evo14(v) must equal stock ColorToLUTEntry / GammaToEvo (written out below).
- nv_rs_lut_ctm_to_csc(v) must equal stock nvidia-drm ctm_val_to_csc_val (written out below).
"""
import subprocess
import tempfile
import unittest
from pathlib import Path

import numpy as np

ROOT = Path(__file__).resolve().parents[2]
HEADER = ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_lut.h"

CTM_CASES = [
    0,
    1 << 32,                      # 1.0
    (1 << 63) | (1 << 32),        # -1.0
    (1 << 31),                    # 0.5
    (1 << 63) | (1 << 31),        # -0.5
    0x0000_0001_8000_ffff,        # 1.5 + low bits dropped
    0x7fff_ffff_ffff_ffff,        # huge positive, truncated
    0xffff_ffff_ffff_ffff,        # huge negative, truncated
    (1 << 63),                    # -0
    0x0000_0003_1234_5678,
]

C_MAIN = r"""
#include <stdint.h>
#include <stdio.h>
typedef uint16_t u16; typedef uint32_t u32; typedef uint64_t u64; typedef int32_t s32;
#include "%s"
int main(void) {
    static const u64 ctm[] = { %s };
    for (u32 c = 0; c < 65536; c++) printf("%%u\n", nv_rs_lut_unorm16_to_fp16((u16)c));
    for (u32 i = 0; i < 1024; i++) printf("%%u\n", nv_rs_lut_unorm10_to_fp16(i));
    for (u32 c = 0; c < 65536; c++) printf("%%u\n", nv_rs_lut_unorm16_to_evo14((u16)c));
    for (u32 i = 0; i < sizeof(ctm) / sizeof(ctm[0]); i++) printf("%%d\n", nv_rs_lut_ctm_to_csc(ctm[i]));
    return 0;
}
"""


def stock_ctm_val_to_csc_val(v):
    sign = v & (1 << 63)
    magnitude = v & ~(1 << 63)
    csc = (magnitude >> 16) & ((1 << 31) - 1)
    return -csc if sign else csc


class KmsLut(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "t.c"
            exe = Path(tmp) / "t"
            src.write_text(C_MAIN % (HEADER, ", ".join(f"{v:#x}ULL" for v in CTM_CASES)))
            subprocess.run(["cc", "-O2", "-Wall", "-Werror", "-o", str(exe), str(src)], check=True)
            out = subprocess.run([str(exe)], check=True, capture_output=True, text=True).stdout
        vals = [int(x) for x in out.split()]
        cls.u16 = vals[:65536]
        cls.u10 = vals[65536:65536 + 1024]
        cls.evo14 = vals[65536 + 1024:2 * 65536 + 1024]
        cls.ctm = vals[2 * 65536 + 1024:]

    def test_unorm16_to_fp16_matches_ieee(self):
        c = np.arange(65536, dtype=np.float32)
        want = (c / np.float32(65535.0)).astype(np.float16).view(np.uint16)
        bad = [i for i in range(65536) if self.u16[i] != int(want[i])]
        self.assertEqual(bad[:10], [], f"{len(bad)} mismatches")

    def test_unorm10_to_fp16_matches_ieee(self):
        want = (np.arange(1024, dtype=np.float32) / np.float32(1024.0)).astype(np.float16).view(np.uint16)
        self.assertEqual(self.u10, [int(x) for x in want])

    def test_unorm16_to_evo14_matches_stock(self):
        # stock: NvU16 val14bit = val >> 2; return (val14bit & ~7) + 24576;
        self.assertEqual(self.evo14, [(((v >> 2) & ~7) + 24576) & 0xffff for v in range(65536)])

    def test_ctm_to_csc_matches_stock(self):
        want = [((stock_ctm_val_to_csc_val(v) + 2**31) % 2**32) - 2**31 for v in CTM_CASES]
        self.assertEqual(self.ctm, want)


if __name__ == "__main__":
    unittest.main()
