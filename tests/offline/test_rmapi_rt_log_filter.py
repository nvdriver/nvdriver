"""The rt failure log in rmapi_node.c stays quiet for NVML's expected NOT_SUPPORTED polls (#2354)."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"

HARNESS = r"""
#include <stdint.h>
#include <stdio.h>
typedef uint32_t u32;
#define pr_info_ratelimited(...) (logged = 1)

static int logs(u32 command, u32 id, u32 st)
{
    struct { u32 command; } request = { command };
    unsigned char top[64] = { 0 };
    int logged = 0;

    %s
    (void)top;
    return logged;
}

int main(void)
{
    static const struct { u32 command, id, st; int logged; } cases[] = {
        { 0x2b, 0xc639, 0x56, 0 }, { 0x2b, 0xc640, 0x56, 0 },
        { 0x2a, 0x2080a61d, 0x56, 0 }, { 0x2a, 0x2080852f, 0x56, 0 },
        { 0x2a, 0x2080012f, 0x56, 0 },
        /* other statuses and other ids are still reported */
        { 0x2b, 0xc639, 0x1f, 1 }, { 0x2b, 0xc640, 0x40, 1 },
        { 0x2a, 0x2080a61d, 0x40, 1 }, { 0x2a, 0x2080852f, 0x1f, 1 },
        { 0x2a, 0x2080a618, 0x56, 1 }, { 0x2b, 0xc637, 0x56, 1 },
    };
    int failed = 0;

    for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); i++)
        if (logs(cases[i].command, cases[i].id, cases[i].st) != cases[i].logged) {
            printf("command %%#x id %%#x status %%#x: expected logged=%%d\n",
                   cases[i].command, cases[i].id, cases[i].st, cases[i].logged);
            failed = 1;
        }
    return failed;
}
"""


@unittest.skipUnless(shutil.which("cc"), "needs a C compiler")
class RtLogFilterTests(unittest.TestCase):
    def test_expected_unsupported_polls_are_not_logged(self):
        source = SOURCE.read_text()
        start = source.index("if (st != 0 && request.command == 0x2b &&")
        end = source.index("id, st, *(u32 *)(top + 24));", start)
        body = source[start:end] + "id, st, *(u32 *)(top + 24));"
        with tempfile.TemporaryDirectory() as tmp:
            unit, binary = Path(tmp) / "filter.c", Path(tmp) / "filter"
            unit.write_text(HARNESS % body)
            subprocess.run(["cc", "-o", str(binary), str(unit)], check=True, timeout=60)
            result = subprocess.run([str(binary)], capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stdout)


if __name__ == "__main__":
    unittest.main()
