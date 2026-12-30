"""Compile the Kepler B1 SOR-selection rank helper against captured register states."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
_VM_TESTS = str(ROOT / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd, run_probe  # noqa: E402

SOURCE = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def helper(text, signature):
    a = text.index("static " + signature + "(")
    return text[a:text.index("\n}", a) + 2]


FIXTURE = r"""
#include <assert.h>
#include <stdint.h>
#include <stdio.h>

typedef uint32_t u32;
#define NVDISP_SOR_PROTO_DP_A 8U
#define NVDISP_SOR_PROTO_DP_B 9U

HELPERS

int main(void)
{
    /* mbp113 night-boot state: SOR0 retained a TMDS route and nonzero drive
     * with dpctrl clear, while the eDP panel's SOR2 kept DP control enabled. */
    u32 sor0 = kep_sor_state_rank(0x202U, 0x0U, 0x37373737U, 0xaU);
    u32 sor2 = kep_sor_state_rank(0x0U, 0xf4001U, 0x25252525U, 0xaU);
    assert(sor0 == 2U);
    assert(sor2 == 3U);
    assert(sor2 > sor0);

    /* A live DP route outranks any inactive SOR, including one with DPCTRL. */
    assert(kep_sor_state_rank(0x801U, 0x0U, 0x0U, 0x0U) == 4U);
    assert(kep_sor_state_rank(0x902U, 0xf4001U, 0x25252525U, 0xaU) == 4U);

    /* Rate-only and inactive SORs remain distinguishable. */
    assert(kep_sor_state_rank(0x0U, 0x0U, 0x0U, 0xaU) == 1U);
    assert(kep_sor_state_rank(0x0U, 0x0U, 0x0U, 0x0U) == 0U);
    return 0;
}
"""


class KeplerSorSelectTests(unittest.TestCase):
    def test_rank_prefers_programmed_dp_control_over_stale_drive(self):
        text = SOURCE.read_text()
        functions = helper(text, "u32 kep_sor_state_rank")
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "test"
            subprocess.run([*cc_cmd(), "-UNDEBUG", "-std=gnu11", "-Wall", "-Werror",
                            "-x", "c", "-", "-o", str(exe)], check=True, text=True,
                           input=FIXTURE.replace("HELPERS", functions), timeout=60)
            run_probe(exe, "kepler_sor_select")


if __name__ == "__main__":
    unittest.main()
