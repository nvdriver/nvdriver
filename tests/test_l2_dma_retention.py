import pathlib
import re
import subprocess
import tempfile
import unittest


SOURCE = pathlib.Path(__file__).resolve().parents[1] / "kernel-open/nvidia/rmapi_node.c"


def function(name):
    source = SOURCE.read_text()
    match = re.search(r"^.*\b" + re.escape(name) + r"\([^;{}]*\)\s*\{", source, re.MULTILINE)
    assert match is not None, name
    start = match.start()
    brace = source.index("{", start)
    depth = 1
    end = brace + 1
    while depth:
        depth += (source[end] == "{") - (source[end] == "}")
        end += 1
    return source[start:end]


class RetentionTests(unittest.TestCase):
    def test_live_reference_quarantines_dma_before_device_removal(self):
        program = r'''
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint64_t u64;
struct nv_rs_rmapi_alloc { bool l2_evict_failed; };
static struct nv_rs_rmapi_alloc allocation;
static int nv_rs_rmapi_alloc_lock, locked, maps, unmapped, destroyed;
static bool final_reference;
static void mutex_lock(int *p) { (void)p; assert(!locked); locked = 1; }
static void mutex_unlock(int *p) { (void)p; assert(locked); locked = 0; }
static bool nv_rs_alloc_reg_mark_freed_and_put(u64 token, void **ptr, u64 *charge)
{
    assert(locked && token == 42);
    *ptr = &allocation;
    *charge = 4;
    return final_reference;
}
static bool nv_rs_alloc_reg_put_token(u64 token, void **ptr, u64 *charge)
{
    assert(locked && token == 42);
    *ptr = &allocation;
    *charge = 4;
    return final_reference;
}
static void *nv_rs_dma_reg_pop_for_alloc(struct nv_rs_rmapi_alloc *alloc)
{
    assert(locked && alloc == &allocation);
    if (!maps) return NULL;
    maps--;
    return &allocation;
}
static void nv_rs_rmapi_alloc_unmap(struct nv_rs_rmapi_alloc *alloc)
{
    assert(locked && alloc->l2_evict_failed && maps == 0);
    unmapped++;
}
static void nv_rs_rmapi_alloc_destroy(void *alloc, u64 charge)
{
    assert(!locked && alloc == &allocation && charge == 4);
    assert(allocation.l2_evict_failed);
    destroyed++;
}
''' + function("nv_rs_rmapi_keep_dma_maps_locked") + "\n" + function(
            "nv_rs_rmapi_os_finish_unevicted"
        ) + "\n" + function(
            "nv_rs_rmapi_os_retain_unevicted_pages"
        ) + "\n" + function(
            "nv_rs_rmapi_os_quarantine_retained"
        ) + r'''
int main(void)
{
    maps = 2;
    nv_rs_rmapi_os_retain_unevicted_pages(42);
    assert(maps == 0 && unmapped == 1 && destroyed == 0);
    final_reference = true;
    nv_rs_rmapi_os_retain_unevicted_pages(42);
    assert(destroyed == 1 && unmapped == 1);

    allocation.l2_evict_failed = false;
    final_reference = false;
    maps = 2;
    nv_rs_rmapi_os_quarantine_retained(42);
    assert(maps == 0 && unmapped == 1 && destroyed == 1 && allocation.l2_evict_failed);
    final_reference = true;
    nv_rs_rmapi_os_quarantine_retained(42);
    assert(destroyed == 2 && unmapped == 1);
    return 0;
}
'''
        with tempfile.TemporaryDirectory() as directory:
            source = pathlib.Path(directory) / "retention.c"
            binary = pathlib.Path(directory) / "retention"
            source.write_text(program)
            subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", str(source), "-o", str(binary)], check=True)
            subprocess.run([str(binary)], check=True)


if __name__ == "__main__":
    unittest.main()
