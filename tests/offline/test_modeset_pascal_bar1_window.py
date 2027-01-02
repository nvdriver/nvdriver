#!/usr/bin/env python3
"""kms_alloc_memory() gives a legacy Pascal buffer that ends above the BAR1 identity window no bar1_phys (SD-5257).

The identity map exists only on GP102-GP108 (not GP100, not GSP-RM) and only when BAR1 is at least 256 MiB.
Below that size no map is built, so a buffer there must keep its bar1_phys address. This runs the driver's own
predicate on the chip and BAR1 cases that decide it.
"""

from pathlib import Path
import re
import sys
import unittest

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from _modeset_source import REPO_ROOT, compile_and_run_c, extract_function  # noqa: E402

MODESET_C = REPO_ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"

MOCK = r"""
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define CHECK(c) do { if (!(c)) { printf("line %d: %s\n", __LINE__, #c); exit(1); } } while (0)

struct nv_rs_kms_device {
    struct { u8 is_gsp_rm; u32 arch_family; u64 bar1_size; } caps;
};
"""

CASES = r"""
static struct nv_rs_kms_device dev;

static void set(u32 arch, u8 gsp, u64 bar1)
{
    dev.caps.arch_family = arch;
    dev.caps.is_gsp_rm = gsp;
    dev.caps.bar1_size = bar1;
}

int main(void)
{
    /* GP104 with a 256 MiB BAR1: the window ends at 256 MiB. */
    set(0x131, 0, 256ULL << 20);
    CHECK(!kms_bar1_outside_pascal_window(&dev, 0, 256ULL << 20));
    CHECK(!kms_bar1_outside_pascal_window(&dev, 4ULL << 20, 4ULL << 20));
    CHECK(kms_bar1_outside_pascal_window(&dev, (256ULL << 20) - 4096, 8192));
    CHECK(kms_bar1_outside_pascal_window(&dev, 512ULL << 20, 4096));

    /* GP104 with a BAR1 below 256 MiB: no identity map, so the buffer keeps its bar1_phys. */
    set(0x131, 0, 128ULL << 20);
    CHECK(!kms_bar1_outside_pascal_window(&dev, 200ULL << 20, 1ULL << 20));
    CHECK(!kms_bar1_outside_pascal_window(&dev, 512ULL << 20, 4096));

    /* GP100 (0x130) keeps the pool only, whatever its BAR1. */
    set(0x130, 0, 4096ULL << 20);
    CHECK(!kms_bar1_outside_pascal_window(&dev, 512ULL << 20, 4096));

    /* GSP-RM and the other architectures establish their own BAR1 window. */
    set(0x131, 1, 4096ULL << 20);
    CHECK(!kms_bar1_outside_pascal_window(&dev, 512ULL << 20, 4096));
    set(0x120, 0, 4096ULL << 20);
    CHECK(!kms_bar1_outside_pascal_window(&dev, 512ULL << 20, 4096));
    return 0;
}
"""


class PascalBar1Window(unittest.TestCase):
    def test_outside_window_predicate_follows_chip_and_bar1_size(self) -> None:
        modeset = MODESET_C.read_text(encoding="utf-8")
        define = re.search(r"(?m)^#define NV_RS_KMS_BAR1_IDENTITY_BYTES .*$", modeset)
        self.assertIsNotNone(define, "NV_RS_KMS_BAR1_IDENTITY_BYTES not found")
        code = "\n".join(
            [
                MOCK,
                define.group(0),
                extract_function(modeset, "static bool kms_bar1_outside_pascal_window("),
                CASES,
            ]
        )
        compile_and_run_c(self, "pascal_bar1_window", code)


if __name__ == "__main__":
    unittest.main()
