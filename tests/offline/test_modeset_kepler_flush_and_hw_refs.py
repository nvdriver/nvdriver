#!/usr/bin/env python3
"""Checks for per-GPU Kepler sysmem flush buffers and primary/cursor hardware references."""

from pathlib import Path
import os
import shlex
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
MODESET = REPO_ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def extract_function(source: str, signature: str) -> str:
    start = source.index(signature)
    open_brace = source.index("{", start)
    semi = source.find(";", start, open_brace)
    if semi >= 0:
        start = source.index(signature, semi + 1)
        open_brace = source.index("{", start)
    depth = 0
    for i in range(open_brace, len(source)):
        if source[i] == "{":
            depth += 1
        elif source[i] == "}":
            depth -= 1
            if depth == 0:
                return source[start : i + 2]
    raise AssertionError(signature)


def cc_cmd():
    return shlex.split(os.environ.get("CC", "cc")) or ["cc"]


HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef struct { int v; } atomic_t;
static inline void atomic_set(atomic_t *a, int v) { a->v = v; }

struct nv_rs_kms_memory { u8 is_vidmem; };
struct nv_rs_kms_mem_entry {
    struct nv_rs_kms_memory mem;
    atomic_t kep_hw_ref;
};
struct nv_rs_kms_device {
    struct nv_rs_kms_mem_entry *kep_active_primary[4];
    struct nv_rs_kms_mem_entry *kep_active_cursor[4];
};

static struct nv_rs_kms_mem_entry *kms_mem_entry(struct nv_rs_kms_memory *mem)
{
    return (struct nv_rs_kms_mem_entry *)((char *)mem - offsetof(struct nv_rs_kms_mem_entry, mem));
}

__include_mark__
__include_clear__
__include_commit__

static bool ref(struct nv_rs_kms_mem_entry *e) { return e->kep_hw_ref.v != 0; }

int main(void)
{
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_mem_entry a = { .mem.is_vidmem = 1 };
    struct nv_rs_kms_mem_entry b = { .mem.is_vidmem = 1 };
    struct nv_rs_kms_mem_entry c = { .mem.is_vidmem = 1 };

    memset(&dev, 0, sizeof(dev));

    /* Plain replacement clears the old primary. */
    kms_kepler_commit_active_planes(&dev, 0, &a, NULL);
    assert(ref(&a) && !ref(&b) && !ref(&c));
    kms_kepler_commit_active_planes(&dev, 0, &b, NULL);
    assert(!ref(&a) && ref(&b) && !ref(&c));

    /* Shared primary+cursor: flipping primary away keeps the cursor's reference. */
    kms_kepler_commit_active_planes(&dev, 0, &b, &b);
    kms_kepler_commit_active_planes(&dev, 0, &c, &b);
    assert(ref(&b) && ref(&c) && !ref(&a));
    assert(dev.kep_active_primary[0] == &c && dev.kep_active_cursor[0] == &b);

    /* Swapping primary and cursor keeps both references set. */
    kms_kepler_commit_active_planes(&dev, 0, &b, &c);
    assert(ref(&b) && ref(&c));
    kms_kepler_commit_active_planes(&dev, 0, &c, &b);
    assert(ref(&b) && ref(&c));

    /* Removing a shared allocation clears it only after neither new plane names it. */
    kms_kepler_commit_active_planes(&dev, 0, &a, NULL);
    assert(ref(&a) && !ref(&b) && !ref(&c));

    /* Dropping cursor while primary still names the allocation keeps it marked. */
    kms_kepler_commit_active_planes(&dev, 0, &a, &a);
    kms_kepler_commit_active_planes(&dev, 0, &a, NULL);
    assert(ref(&a));
    kms_kepler_commit_active_planes(&dev, 0, &c, NULL);
    assert(!ref(&a) && ref(&c));
    return 0;
}
"""


class TestModesetKeplerFlushAndRefs(unittest.TestCase):
    def test_sysmem_flush_buffer_is_per_gpu(self) -> None:
        source = MODESET.read_text(encoding="utf-8")
        self.assertNotIn("kep_sysmem_flush_buf", source)
        self.assertNotIn("kep_sysmem_flush_gpu", source)
        snapshot = source[source.index("struct kep_gpu_snapshot {") : source.index("};", source.index("struct kep_gpu_snapshot {")) + 2]
        self.assertIn("struct nv_rs_modeset_dma_buf sysmem_flush;", snapshot)
        program = extract_function(source, "static void kep_program_sysmem_flush(")
        self.assertIn("s = kep_gpu_snapshot_get(dev->gpu_id);", program)
        self.assertIn("nv_rs_modeset_dma_alloc(dev->gpu_id, 4096,", program)
        self.assertIn("s->sysmem_flush.dma_addr", program)
        release = extract_function(source, "static void kep_sysmem_flush_release_gpu(")
        self.assertIn("nv_rs_modeset_dma_park(&s->sysmem_flush, gpu_id, 0U)", release)
        self.assertIn("nv_rs_modeset_dma_free(&s->sysmem_flush)", release)
        free_gpu = extract_function(source, "static void kep_gpu_state_free_gpu(")
        self.assertIn("kep_sysmem_flush_release_gpu(gpu_id);", free_gpu)
        exit_fn = extract_function(source, "static void __exit nv_rs_modeset_exit(")
        self.assertLess(
            exit_fn.index("kep_gpu_state_free_all();"),
            exit_fn.index("kms_kepler_quarantine_exit();"),
        )

    def test_primary_and_cursor_references_survive_shared_swaps(self) -> None:
        source = MODESET.read_text(encoding="utf-8")
        self.assertIn("kms_kepler_commit_active_planes(dev, head, new_primary,", source)
        parts = [
            extract_function(source, "static void kms_kepler_mark_hw_ref("),
            extract_function(source, "static void kms_kepler_clear_hw_ref("),
            extract_function(source, "static void kms_kepler_commit_active_planes("),
        ]
        code = HARNESS
        for token, part in zip(
            ["__include_mark__", "__include_clear__", "__include_commit__"], parts
        ):
            code = code.replace(token, part)
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "kepler_hw_refs"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=code,
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True, timeout=15, cwd=tmp)


if __name__ == "__main__":
    unittest.main()
