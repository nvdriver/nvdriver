#!/usr/bin/env python3
"""Compiled-C regression test for NVKMS cursor-off cache invalidation (#1741).

Verifies that NV_RS_KMS_CMD_SET_CURSOR_IMAGE with surface 0 clears both
hw_cursor_handle_id and hw_cursor_w (in addition to cursor_surface_handle)
under commit_lock + nv_rs_kms_lock, so:
1. A subsequent DRM commit using the same cursor handle and width sees
   cursor_changed == true and re-programs the cursor on Core.
2. kms_move_cursor() rejects moving the disabled cursor (-EINVAL).
"""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

MODESET_SOURCE = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def extract_function(source: str, signature_prefix: str) -> str:
    """Extract a complete C function definition starting with signature_prefix."""
    pos = 0
    while True:
        start = source.index(signature_prefix, pos)
        open_paren = source.index("(", start)
        depth = 0
        close_paren = -1
        for i in range(open_paren, len(source)):
            ch = source[i]
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0:
                    close_paren = i
                    break
        if close_paren < 0:
            raise ValueError(f"Unmatched '(' in {signature_prefix}")
        after = source[close_paren + 1 :].lstrip()
        if after.startswith("{"):
            end = source.index("\n}\n", close_paren) + 3
            return source[start:end]
        pos = close_paren + 1


HARNESS_PREFIX = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;
#define __user
#define __iomem

#define NVDISP_CORE_UPDATE    0x0200U
#define NVDISP_CORE_HEAD_BASE 0x2000U

struct mutex { int held; };
static inline void mutex_lock(struct mutex *m) { m->held++; }
static inline void mutex_unlock(struct mutex *m) { assert(m->held > 0); m->held--; }

static struct mutex nv_rs_modeset_owner_lock;
static struct mutex nv_rs_kms_lock;

struct nv_rs_kms_ioctl_params {
    u64 address;
    u32 size;
};

struct nv_rs_modeset_file { struct mutex lock; };

struct nv_rs_kms_head_commit {
    u32 head;
    u32 cursor_w;
};

struct nv_rs_kms_pb {
    void *cpu_va;
};

struct nv_rs_kms_gpu_caps {
    u32 core_channel_class;
    u32 cursor_channel_class;
};

struct nv_rs_kms_head_state {
    bool hw_active;
    u32 cursor_surface_handle;
    u64 hw_cursor_handle_id;
    u32 hw_cursor_w;
};

struct nv_rs_kms_device {
    struct mutex commit_lock;
    bool removing;
    u8 *disp_bar0;
    bool hw_channels_ready;
    bool cursor_ready[4];
    struct nv_rs_kms_pb core_pb;
    u32 core_put;
    u32 num_heads;
    struct nv_rs_kms_gpu_caps caps;
    struct nv_rs_kms_head_state heads[4];
};

static struct nv_rs_kms_device g_dev;
static int g_cursor_push_calls = 0;
static u32 g_last_hbase = 0;
static int g_core_kickoffs = 0;
static int g_cursor_moves = 0;

static bool kms_dev_removing_locked(const struct nv_rs_kms_device *dev) {
    assert(nv_rs_kms_lock.held > 0);
    return dev->removing;
}

static bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *dev) {
    return dev->caps.core_channel_class >= 0xc97dU;
}

static unsigned long copy_from_user(void *to, const void *from, unsigned long n) {
    memcpy(to, from, n);
    return 0;
}
static unsigned long copy_to_user(void *to, const void *from, unsigned long n) {
    memcpy(to, from, n);
    return 0;
}
static int nv_rs_nvkms_validate_set_cursor_image(u64 addr, u32 size, u32 dev, u32 disp, u32 head) {
    (void)addr; (void)size; (void)dev; (void)disp; (void)head;
    return 0;
}
static int nv_rs_modeset_authorize_disp_head_locked(struct nv_rs_modeset_file *f, u32 dev_h,
                                                    u32 disp_h, u32 head, bool allow_layer_perms,
                                                    struct nv_rs_kms_device **out_dev) {
    (void)dev_h; (void)disp_h; (void)allow_layer_perms;
    assert(nv_rs_modeset_owner_lock.held == 1);
    assert(f->lock.held == 1);
    if (head >= g_dev.num_heads)
        return -EINVAL;
    *out_dev = &g_dev;
    return 0;
}
static bool nv_rs_nvkms_surface_exists(u64 owner, u32 dev, u32 surf) {
    (void)owner; (void)dev; (void)surf;
    return false;
}
static bool nvdisp_pb_make_room(void *ctrl, struct nv_rs_kms_pb *pb, u32 *put, u32 words) {
    (void)ctrl; (void)pb; (void)put; (void)words;
    return true;
}
static void kms_hw_push_cursor_core(struct nv_rs_kms_device *dev, u32 hbase,
                                    const struct nv_rs_kms_head_commit *c) {
    (void)dev; (void)c;
    g_last_hbase = hbase;
    g_cursor_push_calls++;
}
static void nvdisp_pb_push1(struct nv_rs_kms_pb *pb, u32 *put, u32 method, u32 val) {
    (void)pb; (void)method; (void)val;
    (*put)++;
}
static void nvdisp_pb_kickoff(void *ctrl, u32 put) {
    (void)ctrl; (void)put;
    g_core_kickoffs++;
}
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *dev, u32 head, s32 x, s32 y) {
    (void)dev; (void)head; (void)x; (void)y;
    g_cursor_moves++;
}
"""

HARNESS_MAIN = r"""
int main(void) {
    u8 fake_bar0[0x4000] = { 0 };
    u8 fake_pb[256] = { 0 };
    u32 payload[13] = { 0 };
    struct nv_rs_modeset_file f = { 0 };
    struct nv_rs_kms_ioctl_params p = {
        .address = (u64)(uintptr_t)payload,
        .size = sizeof(payload),
    };

    memset(&g_dev, 0, sizeof(g_dev));
    g_dev.disp_bar0 = fake_bar0;
    g_dev.hw_channels_ready = true;
    g_dev.cursor_ready[0] = true;
    g_dev.core_pb.cpu_va = fake_pb;
    g_dev.num_heads = 1;
    g_dev.caps.cursor_channel_class = 0xc57a;

    /* Step 1: DRM commit previously programmed cursor handle 0x1234, width 64. */
    const u64 cur_handle_id = 0x1234ULL;
    const u32 cur_w = 64U;
    g_dev.heads[0].hw_active = true;
    g_dev.heads[0].cursor_surface_handle = 7U;
    g_dev.heads[0].hw_cursor_handle_id = cur_handle_id;
    g_dev.heads[0].hw_cursor_w = cur_w;

    /* Step 2: NVKMS client turns cursor off (surfaceHandle == 0). */
    payload[0] = 1U; /* deviceHandle */
    payload[1] = 1U; /* dispHandle */
    payload[2] = 0U; /* head */
    payload[3] = 0U; /* surfaceHandle = 0 (cursor off) */
    payload[12] = 0xdeadbeefU; /* reply status overwritten with 0 */

    long rc = nv_rs_modeset_set_cursor_image(&f, &p);
    assert(rc == 0);
    assert(payload[12] == 0U);
    assert(g_cursor_push_calls == 1);
    assert(g_core_kickoffs == 1);
    assert(nv_rs_modeset_owner_lock.held == 0);
    assert(f.lock.held == 0);
    assert(g_dev.commit_lock.held == 0);
    assert(nv_rs_kms_lock.held == 0);

    /* Step 3: Cache must be invalidated so the next DRM commit with the same
     * cursor handle + width sees cursor_changed == true and re-programs Core. */
    assert(g_dev.heads[0].cursor_surface_handle == 0U);
    assert(g_dev.heads[0].hw_cursor_handle_id == 0ULL);
    assert(g_dev.heads[0].hw_cursor_w == 0U);
    bool cursor_changed = (g_dev.heads[0].hw_cursor_handle_id != cur_handle_id) ||
                          (g_dev.heads[0].hw_cursor_w != cur_w);
    assert(cursor_changed);

    /* Step 4: kms_move_cursor must reject moving the disabled cursor. */
    assert(kms_move_cursor(&g_dev, 0, 100, 200) == -EINVAL);
    assert(g_cursor_moves == 0);

    /* Step 5: Verify head stride on head 1 for C3-C8 (0x400) vs Blackwell C9+ (0x800). */
    g_dev.num_heads = 2;
    g_dev.cursor_ready[1] = true;
    payload[2] = 1U;
    g_dev.caps.core_channel_class = 0xc67dU;
    assert(nv_rs_modeset_set_cursor_image(&f, &p) == 0);
    assert(g_last_hbase == 0x2400U);

    g_dev.caps.core_channel_class = 0xc97dU;
    assert(nv_rs_modeset_set_cursor_image(&f, &p) == 0);
    assert(g_last_hbase == 0x2800U);

    /* Step 6: GPU-removal early admission cutoff under commit_lock. */
    g_dev.removing = true;
    int kicks_before = g_core_kickoffs;
    assert(nv_rs_modeset_set_cursor_image(&f, &p) == -ENODEV);
    assert(g_core_kickoffs == kicks_before);
    assert(nv_rs_modeset_owner_lock.held == 0);
    assert(f.lock.held == 0);
    assert(g_dev.commit_lock.held == 0);
    assert(nv_rs_kms_lock.held == 0);
    return 0;
}
"""


class TestModesetCursorOff(unittest.TestCase):
    def test_nvkms_cursor_off_invalidates_drm_cursor_cache(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static int kms_move_cursor("),
                extract_function(source, "static long nv_rs_modeset_set_cursor_image("),
            ]
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            src_path = Path(tmpdir) / "test_cursor_off.c"
            bin_path = Path(tmpdir) / "test_cursor_off"
            src_path.write_text(
                HARNESS_PREFIX + "\n" + funcs + "\n" + HARNESS_MAIN,
                encoding="utf-8",
            )
            compile_res = subprocess.run(
                [*cc_cmd(), "-Wall", "-Wextra", "-Werror", str(src_path), "-o", str(bin_path)],
                check=False, capture_output=True,
                text=True,
            )
            self.assertEqual(
                compile_res.returncode,
                0,
                f"compile failed:\nSTDOUT:\n{compile_res.stdout}\nSTDERR:\n{compile_res.stderr}",
            )
            try:
                run_probe(bin_path, "modeset_cursor_off", cwd=tmpdir, capture_output=True, text=True)
            except subprocess.CalledProcessError as exc:
                self.fail(
                    f"test binary failed (rc={exc.returncode}):\nSTDOUT:\n{exc.stdout}\nSTDERR:\n{exc.stderr}"
                )


SOR_HARNESS_PREFIX = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;

#define NV_RS_KMS_MAX_HEADS        4U
#define NVDISP_SOR_NONE            0xffffffffU
#define NV_KMS_H_DISP_COMMON       0x00080003U
#define NV0073_CMD_DFP_ASSIGN_SOR  0x00731152U
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define READ_ONCE(x) (x)

struct nv_rs_kms_gpu_caps {
    u32 max_sors;
};

struct nv_rs_kms_mode_timings {
    u32 hdisplay;
};

struct nv_rs_kms_head_state {
    bool hw_active;
    bool hw_detach_pending;
    bool hw_boot_detached;
    bool hw_win_off;
    u32 hw_dpy_id;
    u32 hw_sor;
    struct nv_rs_kms_mode_timings hw_mode;
};

struct nv_rs_kms_device {
    bool dp_manual_enabled;
    u32 h_client;
    u32 num_heads;
    u32 ca_boot_dpy;
    u32 ca_boot_head;
    u32 ca_boot_sor;
    struct nv_rs_kms_gpu_caps caps;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
};

static u32 g_rm_status = 0U;
static u32 g_rm_calls = 0U;
static u32 g_last_dpy_id = 0U;
static u32 g_last_exclude_mask = 0xffffffffU;
static u32 g_rm_assign_list[4][2];
static u32 g_rm_reserved_sor_mask = 0U;
static u32 g_rm_reply_flags = 0U;

static u32 kms_rm_control(u32 h_client, u32 h_obj, u32 cmd, void *params, u32 params_size)
{
    u8 *buf = (u8 *)params;
    u32 i;

    assert(h_client != 0U);
    assert(h_obj == NV_KMS_H_DISP_COMMON);
    assert(cmd == NV0073_CMD_DFP_ASSIGN_SOR);
    assert(params_size == 80U);
    g_rm_calls++;
    memcpy(&g_last_dpy_id, buf + 4, sizeof(g_last_dpy_id));
    memcpy(&g_last_exclude_mask, buf + 8, sizeof(g_last_exclude_mask));
    if (g_rm_status != 0U)
        return g_rm_status;
    for (i = 0; i < 4U; i++) {
        memcpy(buf + 0x28U + i * 8U, &g_rm_assign_list[i][0], sizeof(u32));
        memcpy(buf + 0x2cU + i * 8U, &g_rm_assign_list[i][1], sizeof(u32));
    }
    memcpy(buf + 0x48U, &g_rm_reserved_sor_mask, sizeof(u32));
    memcpy(buf + 0x4cU, &g_rm_reply_flags, sizeof(u32));
    return 0U;
}
"""

SOR_HARNESS_MAIN = r"""
static void reset_rm_mock(u32 status)
{
    g_rm_status = status;
    g_rm_calls = 0U;
    g_last_dpy_id = 0U;
    g_last_exclude_mask = 0xffffffffU;
    memset(g_rm_assign_list, 0, sizeof(g_rm_assign_list));
    g_rm_reserved_sor_mask = 0U;
    g_rm_reply_flags = 0U;
}

int main(void)
{
    struct nv_rs_kms_device dev;
    u32 sor;

    /* (a) Single head: no active peer head -> sorExcludeMask == 0 */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0x1111U;
    dev.num_heads = 2U;
    dev.caps.max_sors = 4U;
    reset_rm_mock(0U);
    g_rm_assign_list[0][0] = 0x100U;
    g_rm_assign_list[0][1] = 1U;
    sor = kms_assign_sor_gsp(&dev, 0U, 0x100U, 0U);
    assert(g_rm_calls == 1U);
    assert(g_last_dpy_id == 0x100U);
    assert(g_last_exclude_mask == 0U);
    assert(sor == 0U);

    /* (b) Dual-head exclusion: Head 0 active on dpy=0x100, hw_sor=0 ->
     * committing Head 1 dpy=0x200 sets sorExcludeMask=0x1 and skips SOR 0. */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0x1111U;
    dev.num_heads = 2U;
    dev.caps.max_sors = 4U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x100U;
    dev.heads[0].hw_sor = 0U;
    reset_rm_mock(0U);
    g_rm_assign_list[0][0] = 0x200U;
    g_rm_assign_list[0][1] = 1U;
    g_rm_assign_list[1][0] = 0x200U;
    g_rm_assign_list[1][1] = 1U;
    sor = kms_assign_sor_gsp(&dev, 1U, 0x200U, 1U);
    if (g_last_exclude_mask != 0x1U || sor != 1U) {
        fprintf(stderr, "FAIL dual-head: exclude=0x%x sor=%u\n",
                g_last_exclude_mask, sor);
        return 2;
    }

    /* (c) Same-display re-commit does NOT exclude its own hw_sor=0 */
    reset_rm_mock(0U);
    g_rm_assign_list[0][0] = 0x100U;
    g_rm_assign_list[0][1] = 1U;
    sor = kms_assign_sor_gsp(&dev, 0U, 0x100U, 0U);
    assert(g_last_exclude_mask == 0U);
    assert(sor == 0U);

    /* (c2) Active-head connector change: Head 0 active on dpy=0x100/sor=0,
     * Head 1 active on dpy=0x200/sor=1 -> committing Head 0 to new dpy=0x400
     * excludes Head 1's SOR 1 while keeping Head 0's own SOR 0 unexcluded. */
    dev.heads[1].hw_active = true;
    dev.heads[1].hw_dpy_id = 0x200U;
    dev.heads[1].hw_sor = 1U;
    reset_rm_mock(0U);
    g_rm_assign_list[0][0] = 0x400U;
    g_rm_assign_list[0][1] = 1U;
    g_rm_assign_list[2][0] = 0x400U;
    g_rm_assign_list[2][1] = 2U;
    sor = kms_assign_sor_gsp(&dev, 0U, 0x400U, 0U);
    assert(g_last_exclude_mask == (1U << 1));
    assert(sor == 0U);

    /* (d) Inactive head and NVDISP_SOR_NONE head are NOT excluded */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0x1111U;
    dev.num_heads = 4U;
    dev.caps.max_sors = 4U;
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_dpy_id = 0x100U;
    dev.heads[0].hw_sor = 0U;
    dev.heads[1].hw_active = true;
    dev.heads[1].hw_dpy_id = 0x200U;
    dev.heads[1].hw_sor = NVDISP_SOR_NONE;
    dev.heads[2].hw_active = true;
    dev.heads[2].hw_dpy_id = 0x400U;
    dev.heads[2].hw_sor = 2U;
    reset_rm_mock(0U);
    g_rm_assign_list[1][0] = 0x800U;
    g_rm_assign_list[1][1] = 1U;
    g_rm_assign_list[2][0] = 0x800U;
    g_rm_assign_list[2][1] = 2U;
    sor = kms_assign_sor_gsp(&dev, 3U, 0x800U, 0U);
    assert(g_last_exclude_mask == (1U << 2));
    assert(sor == 1U);

    /* (d2) hw_detach_pending peer head (e.g. ca_restore_boot firmware head):
     * excluded when hw_dpy_id != 0, not excluded when hw_dpy_id == 0. */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0x1111U;
    dev.num_heads = 3U;
    dev.caps.max_sors = 4U;
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_detach_pending = true;
    dev.heads[0].hw_dpy_id = 0x100U;
    dev.heads[0].hw_sor = 0U;
    dev.heads[1].hw_active = false;
    dev.heads[1].hw_detach_pending = true;
    dev.heads[1].hw_dpy_id = 0U;
    dev.heads[1].hw_sor = 1U;
    reset_rm_mock(0U);
    g_rm_assign_list[0][0] = 0x800U;
    g_rm_assign_list[0][1] = 1U;
    g_rm_assign_list[1][0] = 0x800U;
    g_rm_assign_list[1][1] = 1U;
    sor = kms_assign_sor_gsp(&dev, 2U, 0x800U, 1U);
    assert(g_last_exclude_mask == (1U << 0));
    assert(sor == 1U);

    /* (e) RM failure / empty list / no h_client:
     * - unexcluded in-range fallback is preserved unchanged;
     * - excluded fallback (occupied by another active head) returns NVDISP_SOR_NONE
     *   rather than silently colliding on an occupied SOR. */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0x1111U;
    dev.num_heads = 2U;
    dev.caps.max_sors = 4U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x100U;
    dev.heads[0].hw_sor = 0U;
    reset_rm_mock(1U);
    sor = kms_assign_sor_gsp(&dev, 1U, 0x200U, 1U);
    assert(g_last_exclude_mask == 0x1U);
    assert(sor == 1U);
    sor = kms_assign_sor_gsp(&dev, 1U, 0x200U, 0U);
    assert(g_last_exclude_mask == 0x1U);
    assert(sor == NVDISP_SOR_NONE);

    reset_rm_mock(0U);
    sor = kms_assign_sor_gsp(&dev, 1U, 0x200U, 1U);
    assert(g_last_exclude_mask == 0x1U);
    assert(sor == 1U);
    sor = kms_assign_sor_gsp(&dev, 1U, 0x200U, 0U);
    assert(g_last_exclude_mask == 0x1U);
    assert(sor == NVDISP_SOR_NONE);

    dev.h_client = 0U;
    sor = kms_assign_sor_gsp(&dev, 1U, 0x200U, 1U);
    assert(sor == 1U);
    sor = kms_assign_sor_gsp(&dev, 1U, 0x200U, 0U);
    assert(sor == NVDISP_SOR_NONE);

    /* (f) RM returning st == 0 with ONLY an excluded SOR returns NVDISP_SOR_NONE
     * (even when fallback is unexcluded), never stealing an occupied peer SOR. */
    dev.h_client = 0x1111U;
    reset_rm_mock(0U);
    g_rm_assign_list[0][0] = 0x200U;
    g_rm_assign_list[0][1] = 1U;
    sor = kms_assign_sor_gsp(&dev, 1U, 0x200U, 1U);
    assert(g_last_exclude_mask == 0x1U);
    assert(sor == NVDISP_SOR_NONE);

    /* (g) Direct kms_assign_sor_gsp_excl exhaustion & bounds:
     * all-excluded (e.g. max_sors=2, sor_exclude_mask=0x3, fallback=0),
     * excluded fallback, or out-of-range fallback return NVDISP_SOR_NONE on RM
     * failure, no-match, or missing h_client. */
    dev.caps.max_sors = 2U;
    reset_rm_mock(1U);
    assert(kms_assign_sor_gsp_excl(&dev, 0x200U, 0U, 0x3U) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp_excl(&dev, 0x200U, 1U, 0x3U) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp_excl(&dev, 0x200U, 99U, 0x0U) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp_excl(&dev, 0x200U, 1U, 0x1U) == 1U);
    reset_rm_mock(0U);
    assert(kms_assign_sor_gsp_excl(&dev, 0x200U, 0U, 0x3U) == NVDISP_SOR_NONE);
    dev.h_client = 0U;
    assert(kms_assign_sor_gsp_excl(&dev, 0x200U, 0U, 0x3U) == NVDISP_SOR_NONE);

    /* (h) Bounds check: sorAssignList has only 4 entries (+0x28..+0x47);
     * non-zero reservedSorMask (+0x48) and flags (+0x4c) must NOT be read as
     * sor=4 even when max_sors == 8. */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0x1111U;
    dev.num_heads = 2U;
    dev.caps.max_sors = 8U;
    reset_rm_mock(0U);
    g_rm_reserved_sor_mask = 0x100U;
    g_rm_reply_flags = 1U;
    sor = kms_assign_sor_gsp_excl(&dev, 0x100U, 2U, 0U);
    assert(sor == 2U);
    sor = kms_assign_sor_gsp(&dev, 0U, 0x100U, 2U);
    assert(sor == 2U);

    /* (i) kms_sor_precheck_available returns false when all max_sors SORs are
     * excluded by active/detach-pending peer heads or when !h_client with an
     * excluded fallback, and returns true when at least one unexcluded SOR
     * remains. */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0x1111U;
    dev.num_heads = 3U;
    dev.caps.max_sors = 2U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x100U;
    dev.heads[0].hw_sor = 0U;
    assert(kms_sor_precheck_available(&dev, 2U, 0x400U, 0U));

    dev.heads[1].hw_active = false;
    dev.heads[1].hw_detach_pending = true;
    dev.heads[1].hw_dpy_id = 0x200U;
    dev.heads[1].hw_sor = 1U;
    assert(!kms_sor_precheck_available(&dev, 2U, 0x400U, 0U));
    /* Same display as a peer head does not exclude that peer's SOR. */
    assert(kms_sor_precheck_available(&dev, 2U, 0x200U, 0U));

    /* !h_client (or dpy_id == 0): precheck mirrors safe_fallback exclusion. */
    dev.heads[1].hw_detach_pending = false;
    dev.h_client = 0U;
    assert(!kms_sor_precheck_available(&dev, 2U, 0x400U, 0U));
    assert(!kms_sor_precheck_available(&dev, 2U, 0x400U, 2U));
    assert(kms_sor_precheck_available(&dev, 2U, 0x400U, 1U));
    dev.h_client = 0x1111U;
    assert(!kms_sor_precheck_available(&dev, 2U, 0U, 0U));
    assert(kms_sor_precheck_available(&dev, 2U, 0U, 1U));

    /* (j) max_sors = 6U with SOR 0..3 excluded (sor_exclude_mask = 0x0fU):
     * - When dev.h_client != 0 && dpy_id != 0U, RM's sorAssignList[4] can only
     *   return SORs 0..3, so precheck returns false for fallback=0, 4, and 6
     *   and kms_assign_sor_gsp / kms_assign_sor_gsp_excl return NVDISP_SOR_NONE
     *   without issuing an RM control (g_rm_calls == 0U).
     * - When !dev.h_client || dpy_id == 0U, both precheck and assignment match
     *   kms_safe_fallback_sor (0 -> false/NONE, 4 -> true/4U, 6 -> false/NONE). */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0x1111U;
    dev.num_heads = NV_RS_KMS_MAX_HEADS;
    dev.caps.max_sors = 6U;
    for (u32 h = 0U; h < NV_RS_KMS_MAX_HEADS; h++) {
        dev.heads[h].hw_active = true;
        dev.heads[h].hw_dpy_id = 0x100U + h;
        dev.heads[h].hw_sor = h;
    }
    assert(kms_build_sor_exclude_mask(&dev, NV_RS_KMS_MAX_HEADS, 0x500U) == 0x0fU);
    reset_rm_mock(0U);
    g_rm_assign_list[0][0] = 0x500U;
    g_rm_assign_list[0][1] = 1U;
    assert(!kms_sor_precheck_available(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 0U));
    assert(!kms_sor_precheck_available(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 4U));
    assert(!kms_sor_precheck_available(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 6U));
    assert(kms_assign_sor_gsp(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 0U) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 4U) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 6U) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp_excl(&dev, 0x500U, 0U, 0x0fU) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp_excl(&dev, 0x500U, 4U, 0x0fU) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp_excl(&dev, 0x500U, 6U, 0x0fU) == NVDISP_SOR_NONE);
    assert(g_rm_calls == 0U);

    dev.h_client = 0U;
    assert(!kms_sor_precheck_available(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 0U));
    assert(kms_sor_precheck_available(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 4U));
    assert(!kms_sor_precheck_available(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 6U));
    assert(kms_assign_sor_gsp(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 0U) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 4U) == 4U);
    assert(kms_assign_sor_gsp(&dev, NV_RS_KMS_MAX_HEADS, 0x500U, 6U) == NVDISP_SOR_NONE);

    dev.h_client = 0x1111U;
    assert(!kms_sor_precheck_available(&dev, NV_RS_KMS_MAX_HEADS, 0U, 0U));
    assert(kms_sor_precheck_available(&dev, NV_RS_KMS_MAX_HEADS, 0U, 4U));
    assert(!kms_sor_precheck_available(&dev, NV_RS_KMS_MAX_HEADS, 0U, 6U));
    assert(kms_assign_sor_gsp(&dev, NV_RS_KMS_MAX_HEADS, 0U, 0U) == NVDISP_SOR_NONE);
    assert(kms_assign_sor_gsp(&dev, NV_RS_KMS_MAX_HEADS, 0U, 4U) == 4U);
    assert(kms_assign_sor_gsp(&dev, NV_RS_KMS_MAX_HEADS, 0U, 6U) == NVDISP_SOR_NONE);
    assert(g_rm_calls == 0U);

    /* (k) Unadopted live firmware-owned boot head (hw_active/hw_detach_pending
     * unset, hw_dpy_id/hw_sor unset, hw_boot_detached false) excludes
     * ca_boot_sor for peer commits targeting other displays—even when
     * dp_manual_enabled or hw_win_off is set—until hw_boot_detached, hw_mode,
     * or hw_active marks that the firmware binding has ended. */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0x1111U;
    dev.num_heads = 2U;
    dev.caps.max_sors = 2U;
    dev.ca_boot_dpy = 0x2000U;
    dev.ca_boot_head = 0U;
    dev.ca_boot_sor = 1U;
    assert(kms_build_sor_exclude_mask(&dev, 1U, 0x4000U) == (1U << 1));
    assert(kms_build_sor_exclude_mask(&dev, 1U, 0x2000U) == 0U);
    assert(kms_build_sor_exclude_mask(&dev, 0U, 0x4000U) == 0U);
    reset_rm_mock(0U);
    g_rm_assign_list[1][0] = 0x4000U;
    g_rm_assign_list[1][1] = 1U;
    assert(kms_assign_sor_gsp(&dev, 1U, 0x4000U, 1U) == NVDISP_SOR_NONE);
    assert(g_last_exclude_mask == (1U << 1));

    /* Peer occupying SOR 0 + unadopted boot head on SOR 1 exhausts max_sors=2. */
    dev.num_heads = 3U;
    dev.heads[2].hw_active = true;
    dev.heads[2].hw_dpy_id = 0x8000U;
    dev.heads[2].hw_sor = 0U;
    assert(!kms_sor_precheck_available(&dev, 1U, 0x4000U, 0U));
    assert(kms_sor_precheck_available(&dev, 1U, 0x2000U, 1U));

    /* Neither dp_manual_enabled nor hw_win_off alone detaches Core SOR_SET_CTRL. */
    dev.heads[2].hw_active = false;
    dev.dp_manual_enabled = true;
    assert(kms_build_sor_exclude_mask(&dev, 1U, 0x4000U) == (1U << 1));
    dev.dp_manual_enabled = false;
    dev.heads[0].hw_win_off = true;
    assert(kms_build_sor_exclude_mask(&dev, 1U, 0x4000U) == (1U << 1));

    /* Confirmed disable sets hw_boot_detached while hw_win_off stays false and
     * ca_boot_dpy stays non-zero, releasing ca_boot_sor to peer commits. */
    dev.heads[0].hw_win_off = false;
    dev.heads[0].hw_boot_detached = true;
    assert(kms_build_sor_exclude_mask(&dev, 1U, 0x4000U) == 0U);
    assert(kms_sor_precheck_available(&dev, 1U, 0x4000U, 1U));
    reset_rm_mock(0U);
    g_rm_assign_list[1][0] = 0x4000U;
    g_rm_assign_list[1][1] = 1U;
    assert(kms_assign_sor_gsp(&dev, 1U, 0x4000U, 1U) == 1U);
    assert(g_last_exclude_mask == 0U);

    /* Mode programmed (hw_mode.hdisplay) or active head without SOR also ends
     * the boot-branch exclusion. */
    dev.heads[0].hw_boot_detached = false;
    dev.heads[0].hw_mode.hdisplay = 1920U;
    assert(kms_build_sor_exclude_mask(&dev, 1U, 0x4000U) == 0U);
    dev.heads[0].hw_mode.hdisplay = 0U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_sor = NVDISP_SOR_NONE;
    assert(kms_build_sor_exclude_mask(&dev, 1U, 0x4000U) == 0U);

    return 0;
}
"""


class TestModesetSorExcludeMask(unittest.TestCase):
    def test_assign_sor_excludes_active_heads(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static u32 kms_sor_scan_count("),
                extract_function(source, "static u32 kms_safe_fallback_sor("),
                extract_function(source, "static bool ca_boot_binding_live("),
                extract_function(source, "static u32 kms_assign_sor_gsp_excl("),
                extract_function(source, "static u32 kms_build_sor_exclude_mask("),
                extract_function(source, "static bool kms_sor_precheck_available("),
                extract_function(source, "static u32 kms_assign_sor_gsp("),
            ]
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            src_path = Path(tmpdir) / "test_sor_exclude.c"
            bin_path = Path(tmpdir) / "test_sor_exclude"
            src_path.write_text(
                SOR_HARNESS_PREFIX + "\n" + funcs + "\n" + SOR_HARNESS_MAIN,
                encoding="utf-8",
            )
            compile_res = subprocess.run(
                [*cc_cmd(), "-Wall", "-Wextra", "-Werror", str(src_path), "-o", str(bin_path)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                compile_res.returncode,
                0,
                f"compile failed:\nSTDOUT:\n{compile_res.stdout}\nSTDERR:\n{compile_res.stderr}",
            )
            try:
                run_probe(bin_path, "modeset_sor_exclude", cwd=tmpdir, capture_output=True, text=True)
            except subprocess.CalledProcessError as exc:
                self.fail(
                    f"test binary failed (rc={exc.returncode}):\nSTDOUT:\n{exc.stdout}\nSTDERR:\n{exc.stderr}"
                )


if __name__ == "__main__":
    unittest.main()
