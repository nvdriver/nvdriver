#!/usr/bin/env python3
"""Offline checks for the tri-state `gp100_cold_post` module parameter (2 auto / 1 force / 0 off)."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
OWNER = ROOT / "kernel-open/nvidia/gpu_owner.c"
HEADER = ROOT / "kernel-open/nvidia/gpu_owner.h"
CORE = ROOT / "src/nvidia/src/gpu/gp100_cold_post.rs"
FFI = ROOT / "tests/kernel-unit/ffi.c"
DOCS = ROOT / "docs/MODULE_PARAMETERS.md"
DIVERGENCES = ROOT / "docs/STOCK_DIVERGENCES.md"
INSTALL = ROOT / "docs/INSTALL.md"


def production_param_source() -> str:
    """The production `gp100_cold_post` parameter code, verbatim from `gpu_owner.c`.

    The harness compiles this text, so a change to the production setter is what the test
    runs; only the kernel helpers the code names are mocked.
    """
    owner = OWNER.read_text(encoding="utf-8")
    start = owner.index("static unsigned int gp100_cold_post = 2;")
    end = owner.index("unsigned int nv_rs_gp100_cold_post(void)", start)
    return owner[start : owner.index("\n", end) + 1]


# POSIX host stand-ins for the parts of <linux/moduleparam.h>, <linux/ctype.h> and
# <linux/kstrtox.h> that the production parameter code names.
KERNEL_MOCKS = """
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <string.h>

#define isdigit(c) ((unsigned int)((c) - '0') < 10u)
#define READ_ONCE(x) (*(volatile __typeof__(x) *)&(x))
#define WRITE_ONCE(x, val) do { *(volatile __typeof__(x) *)&(x) = (val); } while (0)

struct kernel_param { const char *name; void *arg; };
struct kernel_param_ops {
    unsigned int flags;
    int (*set)(const char *val, const struct kernel_param *kp);
    int (*get)(char *buffer, const struct kernel_param *kp);
};
#define KERNEL_PARAM_OPS_FL_NOARG 1u

static int param_get_uint(char *buffer, const struct kernel_param *kp)
{
    (void)buffer;
    (void)kp;
    return 0;
}

/* lib/kstrtox.c: only the first letter counts; 'o' reads one letter more. */
static int kstrtobool(const char *s, bool *res)
{
    if (!s)
        return -22;
    switch (s[0]) {
    case 'y': case 'Y': case '1': case 't': case 'T':
        *res = true;
        return 0;
    case 'n': case 'N': case 'f': case 'F': case '0':
        *res = false;
        return 0;
    case 'o': case 'O':
        if (s[1] == 'n' || s[1] == 'N') {
            *res = true;
            return 0;
        }
        if (s[1] == 'f' || s[1] == 'F') {
            *res = false;
            return 0;
        }
        return -22;
    default:
        return -22;
    }
}

/* Exposes what production registers with module_param_cb to the harness. */
#define module_param_cb(name, ops, arg, perm) \
    static const struct kernel_param_ops *mock_ops_##name(void) { return (ops); } \
    static void *mock_arg_##name(void) { return (arg); }
#define MODULE_PARM_DESC(name, desc) \
    static const char mock_desc_##name[] __attribute__((unused)) = (desc)
"""

PARAM_HARNESS_MAIN = """
int main(void)
{
    struct kernel_param kp = { "gp100_cold_post", mock_arg_gp100_cold_post() };
    const struct kernel_param_ops *ops = mock_ops_gp100_cold_post();

    assert(kp.arg == &gp100_cold_post);
    assert(ops == &nv_rs_gp100_cold_post_ops);
    assert(ops->flags == KERNEL_PARAM_OPS_FL_NOARG);
    assert(ops->set != NULL && ops->get == param_get_uint);
    assert(nv_rs_gp100_cold_post() == 2);

    /* The three explicit values, with and without the newline a sysfs write carries. */
    assert(ops->set("0", &kp) == 0 && nv_rs_gp100_cold_post() == 0);
    assert(ops->set("1", &kp) == 0 && nv_rs_gp100_cold_post() == 1);
    assert(ops->set("2", &kp) == 0 && nv_rs_gp100_cold_post() == 2);
    assert(ops->set("0\\n", &kp) == 0 && nv_rs_gp100_cold_post() == 0);
    assert(ops->set("1\\n", &kp) == 0 && nv_rs_gp100_cold_post() == 1);
    assert(ops->set("2\\n", &kp) == 0 && nv_rs_gp100_cold_post() == 2);

    /* Anything else that starts with a digit is refused and leaves the value alone. */
    assert(ops->set("3", &kp) != 0 && nv_rs_gp100_cold_post() == 2);
    assert(ops->set("02", &kp) != 0 && nv_rs_gp100_cold_post() == 2);
    assert(ops->set("12", &kp) != 0 && nv_rs_gp100_cold_post() == 2);

    /* Bool spellings keep their meaning: on/off, and the letters kstrtobool takes. */
    assert(ops->set("off", &kp) == 0 && nv_rs_gp100_cold_post() == 0);
    assert(ops->set("on", &kp) == 0 && nv_rs_gp100_cold_post() == 1);
    assert(ops->set("Off", &kp) == 0 && nv_rs_gp100_cold_post() == 0);
    assert(ops->set("On", &kp) == 0 && nv_rs_gp100_cold_post() == 1);
    assert(ops->set("n", &kp) == 0 && nv_rs_gp100_cold_post() == 0);
    assert(ops->set("y", &kp) == 0 && nv_rs_gp100_cold_post() == 1);
    assert(ops->set("f", &kp) == 0 && nv_rs_gp100_cold_post() == 0);
    assert(ops->set("t", &kp) == 0 && nv_rs_gp100_cold_post() == 1);
    assert(ops->set("maybe", &kp) != 0 && nv_rs_gp100_cold_post() == 1);
    assert(ops->set("o", &kp) != 0 && nv_rs_gp100_cold_post() == 1);

    /* The bare name (KERNEL_PARAM_OPS_FL_NOARG) is the historical 1. */
    assert(ops->set(NULL, &kp) == 0 && nv_rs_gp100_cold_post() == 1);
    return 0;
}
"""


class Gp100ColdPostParamTests(unittest.TestCase):
    def test_default_auto_tri_state_param_and_docs(self) -> None:
        owner = OWNER.read_text(encoding="utf-8")
        self.assertIn("static unsigned int gp100_cold_post = 2;", owner)
        self.assertIn(
            "module_param_cb(gp100_cold_post, &nv_rs_gp100_cold_post_ops, &gp100_cold_post, 0400);",
            owner,
        )
        self.assertIn("MODULE_PARM_DESC(gp100_cold_post,", owner)
        self.assertIn(
            "unsigned int nv_rs_gp100_cold_post(void) { return READ_ONCE(gp100_cold_post); }",
            owner,
        )
        self.assertIn("#include <linux/ctype.h>", owner)
        # Bool compat: digits 0/1/2 single char only, letters via kstrtobool (noarg name = 1).
        self.assertIn("static int nv_rs_gp100_cold_post_set(", owner)
        self.assertIn("if (mode > 2 || (val[1] && strcmp(val + 1,", owner)
        self.assertIn("int error = kstrtobool(val, &on);", owner)
        self.assertIn(".flags = KERNEL_PARAM_OPS_FL_NOARG,", owner)
        self.assertIn(
            "unsigned int nv_rs_gp100_cold_post(void);", HEADER.read_text(encoding="utf-8")
        )
        self.assertIn("static bool gp100_signed_gr;", owner)
        ffi = FFI.read_text(encoding="utf-8")
        self.assertIn(
            "unsigned int nv_rs_gp100_cold_post(void) { return fixture_gp100_cold_post; }",
            ffi,
        )

        docs = DOCS.read_text(encoding="utf-8")
        self.assertIn("`gp100_cold_post=2`", docs)
        self.assertIn("`0` (off, explicit opt-out)", docs)
        self.assertIn("`1` (force, the historical opt-in)", docs)
        self.assertIn("10de:15f8", docs)
        self.assertIn("gp100_cold_post=2", DIVERGENCES.read_text(encoding="utf-8"))
        self.assertIn("gp100_cold_post=2", INSTALL.read_text(encoding="utf-8"))
        self.assertIn("gp100_cold_post=0", INSTALL.read_text(encoding="utf-8"))

        core = CORE.read_text(encoding="utf-8")
        self.assertIn("pub enum ColdPostMode", core)
        self.assertIn("pub const P100_DEVICE_ID: u16 = 0x15f8;", core)
        self.assertIn("pub const fn from_param(value: u32) -> Option<Self>", core)
        self.assertIn("pub const fn admits(self, pci_device: u16) -> bool", core)
        self.assertIn("pub const fn resets_pmu_before_acr(", core)

    def test_c_setter_accepts_only_0_1_2_and_bool_letters(self) -> None:
        block = production_param_source()
        self.assertIn("static int nv_rs_gp100_cold_post_set(", block)
        self.assertIn(
            "unsigned int nv_rs_gp100_cold_post(void) { return READ_ONCE(gp100_cold_post); }",
            block,
        )
        source = KERNEL_MOCKS + "\n" + block + PARAM_HARNESS_MAIN
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "gp100_cold_post_param.c"
            binary = Path(tmp) / "gp100_cold_post_param"
            src.write_text(source, encoding="utf-8")
            subprocess.run(
                [
                    os.environ.get("CC", "cc"),
                    "-std=c11",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    str(src),
                    "-o",
                    str(binary),
                ],
                check=True,
            )
            subprocess.run([str(binary)], check=True, timeout=5)

if __name__ == "__main__":
    unittest.main()
