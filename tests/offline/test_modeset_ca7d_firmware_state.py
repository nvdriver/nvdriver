"""CA7D: a mode set clears what the GOP left in the core channel.

Seen on a GB206 that was the boot VGA device: interlock words 0x10000/0x1, and SOR 1 on head 0
(0x901) when the mode set attached SOR 0 to the same head.
"""

from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"

PROBE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#define __KERNEL__ 1
#define __iomem
typedef uint8_t u8;
typedef uint32_t u32;
#define NVDISP_CORE_SOR_SET_CTRL_BASE 0x0300U
#define NVDISP_CORE_WIN_SET_CTRL_BASE 0x1000U
#define NVDISP_CORE_HEAD_BASE 0x2000U
#define NV_RS_KMS_MAX_HEADS 4U
struct buf { int unused; };
struct nv_rs_kms_device {
    struct { u32 core_channel_class, max_sors; } caps;
    u8 *disp_bar0;
    struct buf core_pb;
    u32 core_put, ca_boot_dpy;
    struct { bool hw_active; } heads[NV_RS_KMS_MAX_HEADS];
};
static u8 bar[0x4000];
static struct { u32 reg, val; } sent[16];
static u32 n_sent;
static u32 readl(const void *p) { u32 v; memcpy(&v, p, sizeof(v)); return v; }
static void put(u32 reg, u32 val) { memcpy(bar + reg, &val, sizeof(val)); }
static void nvdisp_pb_push1(struct buf *pb, u32 *pos, u32 reg, u32 val)
{
    (void)pb;
    assert(n_sent < 16U);
    sent[n_sent].reg = reg;
    sent[n_sent++].val = val;
    *pos += 8U;
}
@FUNCTIONS@
static void set_sors(u32 a, u32 b, u32 c, u32 d)
{
    put(0x300U, a); put(0x320U, b); put(0x340U, c); put(0x360U, d);
    n_sent = 0U;
}
static void set_tiles(u32 a, u32 b, u32 c, u32 d)
{
    const u32 v[4] = { a, b, c, d };
    u32 i;

    for (i = 0U; i < 4U; i++) {
        put(0x2060U + i * 0x800U, v[i]);
        put(0x1014U + i * 0x80U, v[i]);
    }
    n_sent = 0U;
}
static void expect_tile(u32 at, u32 head, u32 size)
{
    assert(sent[at].reg == 0x2060U + head * 0x800U && sent[at].val == 1U << head);
    assert(sent[at + 1U].reg == 0x1014U + head * 0x80U && sent[at + 1U].val == 1U << head);
    assert(sent[at + 2U].reg == 0x6000U + head * 0x200U && sent[at + 2U].val == size);
}
int main(void)
{
    struct nv_rs_kms_device dev = { .caps = { 0xca7dU, 4U }, .disp_bar0 = bar };

    /* Interlocks: always on CA7D, without the opt-in takeover, for every head; no other class. */
    ca_independent_core_update(&dev, 0U);
    ca_independent_core_update(&dev, 1U);
    assert(n_sent == 4U);
    assert(sent[0].reg == 0x218U && sent[0].val == 0U && sent[1].reg == 0x21cU && sent[1].val == 0U);
    assert(sent[2].reg == 0x218U && sent[2].val == 0U && sent[3].reg == 0x21cU && sent[3].val == 0U);

    /* The GB206 case: SOR 0 goes on head 0, the GOP's SOR 1 comes off. */
    set_sors(0x100U, 0x901U, 0x100U, 0x100U);
    ca_release_firmware_sors(&dev, 0U, 0U);
    assert(n_sent == 1U && sent[0].reg == 0x320U && sent[0].val == 0U);

    /* The SOR that is attached next is left to the attach itself. */
    set_sors(0x100U, 0x901U, 0x100U, 0x100U);
    ca_release_firmware_sors(&dev, 0U, 1U);
    assert(n_sent == 0U);

    /* A SOR of another head stays, and so does one that this head shares. */
    set_sors(0x100U, 0x802U, 0x803U, 0x904U);
    ca_release_firmware_sors(&dev, 0U, 0U);
    assert(n_sent == 0U);

    /* Head 1 releases its own SOR only, and nothing is read past the SORs of the GPU. */
    set_sors(0x801U, 0x100U, 0x802U, 0x902U);
    dev.caps.max_sors = 3U;
    ca_release_firmware_sors(&dev, 1U, 1U);
    assert(n_sent == 1U && sent[0].reg == 0x340U && sent[0].val == 0U);

    /* The GOP's head 0 has tiles 0 and 1: its own mode set gives tile 1 back. */
    set_tiles(3U, 0U, 4U, 8U);
    ca_assign_own_tile(&dev, 0U, 1920U);
    assert(n_sent == 3U);
    expect_tile(0U, 0U, 1920U << 16);

    /* Head 1 comes first: head 0, which is off for the driver, gives tile 1 back in the same update. */
    set_tiles(3U, 0U, 4U, 8U);
    ca_assign_own_tile(&dev, 1U, 2560U);
    assert(n_sent == 6U);
    expect_tile(0U, 0U, 0U);
    expect_tile(3U, 1U, 2560U << 16);

    /* A head that the driver runs is left alone, and so is the opt-in takeover. */
    dev.heads[0].hw_active = true;
    set_tiles(1U, 2U, 4U, 8U);
    ca_assign_own_tile(&dev, 1U, 1920U);
    assert(n_sent == 3U);
    expect_tile(0U, 1U, 1920U << 16);
    dev.ca_boot_dpy = 0x200U;
    n_sent = 0U;
    ca_assign_own_tile(&dev, 1U, 1920U);
    assert(n_sent == 0U);
    dev.ca_boot_dpy = 0U;

    dev.caps.core_channel_class = 0xc97dU;
    ca_assign_own_tile(&dev, 1U, 1920U);
    dev.caps.max_sors = 4U;
    set_sors(0x100U, 0x901U, 0x100U, 0x100U);
    ca_release_firmware_sors(&dev, 0U, 0U);
    ca_independent_core_update(&dev, 0U);
    assert(n_sent == 0U);
    return 0;
}
"""


def function(source: str, signature: str) -> str:
    match = re.search(rf"(?m)^{re.escape(signature)}[^;{{]*\n\{{[\s\S]*?\n\}}$", source)
    if match is None:
        raise AssertionError(f"function not found: {signature}")
    return match.group(0)


class Ca7dFirmwareStateTests(unittest.TestCase):
    def setUp(self) -> None:
        self.source = MODESET_C.read_text(encoding="utf-8")

    def test_interlocks_sors_and_tiles(self) -> None:
        functions = "\n".join(function(self.source, f"static void {name}(") for name in (
            "ca_independent_core_update", "ca_release_firmware_sors", "ca_assign_own_tile"))
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(probe)],
                input=PROBE.replace("@FUNCTIONS@", functions), text=True, check=True, timeout=60)
            subprocess.run([str(probe)], check=True, timeout=60)

    def test_the_mode_set_does_all_in_one_update(self) -> None:
        commit = function(self.source, "static int kms_hw_commit_head(")
        tiles = commit.index("ca_assign_own_tile(dev, head, m->hdisplay);")
        release = commit.index("ca_release_firmware_sors(dev, head, sor);")
        attach = commit.index("((sor_proto & 0xfU) << 8) | (1U << head)")
        interlocks = commit.index("ca_independent_core_update(dev, head);")
        update = commit.index("NVDISP_CORE_UPDATE, 0x1U")
        self.assertLess(tiles, release)
        self.assertLess(release, attach)
        self.assertLess(attach, interlocks)
        self.assertLess(interlocks, update)


if __name__ == "__main__":
    unittest.main()
