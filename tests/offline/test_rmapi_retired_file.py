#!/usr/bin/env python3
"""A GPU file that outlived its GPU must not reach the GPU now bound at the same minor.

Such a file holds no runtime PM reference on the replacement, so a register read could hit a suspended GPU.
Compiles the two real ioctl handlers of rmapi_node.c against small stubs.
"""

from pathlib import Path
import os
import shlex
import subprocess
import tempfile
import unittest

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"

PREFIX = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint8_t u8; typedef uint32_t u32; typedef int32_t s32;
#define NV_RS_RMAPI_MAX_GPUS 2
#define CAP_SYS_ADMIN 21
struct file { void *private_data; };
struct nv_rs_rmapi_file { int gpu; u32 generation; };
struct nv_rs_rmapi_gpu_node { bool live; u32 generation; void *cookie; int (*read32)(void *, u32, u32 *); };
static struct nv_rs_rmapi_gpu_node nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS];
static int nv_rs_rmapi_lock, locked, reads, numa = -1;
static void nv_rs_rmapi_lock_acquire(void) { assert(!locked); locked = 1; }
static void mutex_unlock(int *lock) { (void)lock; assert(locked); locked = 0; }
static bool capable(int cap) { (void)cap; return true; }
static bool nv_rs_gpu_slot_is_live_gen(u32 minor, u32 generation)
{
    return nv_rs_rmapi_gpu_nodes[minor].live && nv_rs_rmapi_gpu_nodes[minor].generation == generation;
}
static bool nv_rs_gpu_slot_set_numa(u32 minor, s32 status) { (void)minor; numa = status; return true; }
static int read_intr(void *cookie, u32 offset, u32 *out)
{
    (void)cookie; assert(locked && offset == 0x100); reads++; *out = 0xabcd; return 0;
}
"""

MAIN = r"""
int main(void)
{
    struct nv_rs_rmapi_file context = { .gpu = 0, .generation = 1 };
    struct file file = { &context };
    u32 reply[2];
    s32 status = 3;

    nv_rs_rmapi_gpu_nodes[0] = (struct nv_rs_rmapi_gpu_node){ true, 1, NULL, read_intr };
    assert(nv_rs_rmapi_query_device_intr(&file, (u8 *)reply, 8) == 0);
    assert(reads == 1 && reply[0] == 0xabcd && reply[1] == 0);
    assert(nv_rs_rmapi_set_numa_status(&file, (u8 *)&status, 4) == 0 && numa == 3);

    /* The GPU was unbound and another one bound at the same minor: the old file must not touch it. */
    nv_rs_rmapi_gpu_nodes[0].generation = 2;
    status = 5;
    assert(nv_rs_rmapi_query_device_intr(&file, (u8 *)reply, 8) == 0);
    assert(reads == 1 && reply[0] == 0 && reply[1] == 0);
    assert(nv_rs_rmapi_set_numa_status(&file, (u8 *)&status, 4) == 0 && numa == 3);
    assert(!locked);
    return 0;
}
"""


def function(source: str, prefix: str) -> str:
    start = source.index(prefix)
    return source[start : source.index("\n}\n", start) + 3]


class RetiredFile(unittest.TestCase):
    def test_retired_file_does_not_reach_the_replacement(self) -> None:
        source = SOURCE.read_text(encoding="utf-8")
        code = PREFIX + "\n".join(
            function(source, f"static int nv_rs_rmapi_{name}(") for name in ("query_device_intr", "set_numa_status")
        ) + MAIN
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = Path(tmp) / "t.c", Path(tmp) / "t"
            src.write_text(code, encoding="utf-8")
            cc = shlex.split(os.environ.get("CC", "cc")) or ["cc"]
            subprocess.run([*cc, "-std=gnu11", "-Wall", "-Wextra", "-Werror", src, "-o", exe], check=True)
            subprocess.run([exe], check=True)


if __name__ == "__main__":
    unittest.main()
