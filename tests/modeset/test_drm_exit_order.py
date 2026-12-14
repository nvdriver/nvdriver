#!/usr/bin/env python3
"""Host test: nvidia_rs_drm module exit must turn heads off before disconnecting KMS callbacks.

nv_rs_drm_exit() used to call nv_kms.set_drm_callbacks(NULL) first and only then
drm_dev_unplug() + drm_atomic_helper_shutdown() via nv_rs_drm_destroy_device(). The
shutdown commit (and the fbdev framebuffer removal done by drm_dev_unplug()) waits for
vblank/flip_done on every active CRTC, but nv_rs_drm_cb_vblank() is no longer called once
the callbacks are gone. On silicon (RTX 5070 Ti, GB203, two active heads) that cost a
drm_atomic_helper_wait_for_vblanks WARN plus "flip_done timed out" per CRTC and ~27 s per
rmmod; with heads shut down first, nvidia_rs_drm exit took 81 ms.
"""
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

SRC = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MODESET_SRC = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
ABI_HDR = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h"


def strip_c_comments(text):
    return re.sub(r"/\*.*?\*/|//[^\n]*", "", text, flags=re.S)


def extract_c_function(src, signature_prefix):
    start = src.find(signature_prefix)
    if start == -1:
        raise AssertionError(f"missing {signature_prefix!r}")
    brace = src.find("{", start)
    if brace == -1:
        raise AssertionError(f"missing body brace for {signature_prefix!r}")
    depth = 0
    for idx in range(brace, len(src)):
        ch = src[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return src[start : idx + 1]
    raise AssertionError(f"unterminated body for {signature_prefix!r}")


def function_body(src, name):
    m = re.search(rf"\n(?:static )?(?:void|int) (?:__exit |__init )?{name}\(void\)\n\{{(.*?)\n\}}", src, re.S)
    return m.group(1) if m else None


class DrmExitOrder(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        src = SRC.read_text()
        cls.raw_src = src
        cls.exit_body = strip_c_comments(function_body(src, "nv_rs_drm_exit") or "")
        cls.stop_body = strip_c_comments(function_body(src, "nv_rs_drm_stop_and_drain_devices") or "")
        cls.init_body = strip_c_comments(function_body(src, "nv_rs_drm_init") or "")
        cls.register_body = strip_c_comments(extract_c_function(src, "static int nv_rs_drm_register_gpu("))
        cls.drm_open_body = strip_c_comments(extract_c_function(src, "static int nv_rs_drm_open("))
        cls.export_dmabuf_body = strip_c_comments(extract_c_function(src, "static int nv_rs_ioctl_gem_export_dmabuf_memory("))
        ms_src = MODESET_SRC.read_text(encoding="utf-8")
        cls.ms_remove_body = strip_c_comments(extract_c_function(ms_src, "static void nv_rs_ms_cb_remove("))
        cls.ms_commit_body = strip_c_comments(extract_c_function(ms_src, "static int kms_commit_head("))
        cls.ms_notify_vblank_body = strip_c_comments(extract_c_function(ms_src, "static long nv_rs_modeset_notify_vblank("))

    def test_exit_and_stop_helper_found(self):
        self.assertTrue(self.exit_body)
        self.assertTrue(self.stop_body)

    def test_exit_calls_stop_and_drain_devices(self):
        exit_body = self.exit_body
        stop = exit_body.find("nv_rs_drm_stop_and_drain_devices()")
        destroy_wq = exit_body.find("destroy_workqueue(nv_rs_fence_wq)")
        self.assertNotEqual(stop, -1, "nv_rs_drm_exit() must call nv_rs_drm_stop_and_drain_devices()")
        if destroy_wq != -1:
            self.assertLess(stop, destroy_wq)

    def test_heads_shut_down_before_callbacks_disconnect(self):
        body = self.stop_body
        shutdown = body.find("drm_atomic_helper_shutdown(")
        disconnect = body.find("set_drm_callbacks(NULL)")
        self.assertNotEqual(disconnect, -1, "set_drm_callbacks(NULL) not found")
        self.assertNotEqual(shutdown, -1, "no drm_atomic_helper_shutdown() in nv_rs_drm_stop_and_drain_devices")
        self.assertLess(shutdown, disconnect,
                        "heads must be shut down while the vblank callback is still connected")

    def test_shutdown_not_under_list_lock(self):
        # nv_rs_drm_cb_vblank() takes nv_rs_drm_list_lock to deliver the vblanks the shutdown
        # commit waits for, so the shutdown itself must run with that lock dropped.
        body = self.stop_body
        shutdown = body.find("drm_atomic_helper_shutdown(")
        before = body[:shutdown]
        self.assertGreaterEqual(before.count("mutex_lock(&nv_rs_drm_list_lock)"), 1)
        self.assertEqual(before.count("mutex_lock(&nv_rs_drm_list_lock)"),
                         before.count("mutex_unlock(&nv_rs_drm_list_lock)"))

    def test_devices_pinned_across_shutdown(self):
        body = self.stop_body
        lock = body.find("mutex_lock(&nv_rs_drm_list_lock)")
        get = body.find("drm_dev_get(")
        unlock = body.find("mutex_unlock(&nv_rs_drm_list_lock)")
        shutdown = body.find("drm_atomic_helper_shutdown(")
        put = body.find("drm_dev_put(")
        disconnect = body.find("set_drm_callbacks(NULL)")
        self.assertNotEqual(lock, -1)
        self.assertLess(lock, get)
        self.assertLess(get, unlock)
        self.assertLess(unlock, shutdown)
        self.assertLess(shutdown, put)
        self.assertLess(put, disconnect)

    def test_init_completes_fatal_registration_before_callbacks_and_enum(self):
        body = self.init_body
        cbs_pos = body.find("nv_kms.set_drm_callbacks(&nv_rs_drm_kms_callbacks);")
        self.assertNotEqual(cbs_pos, -1, "set_drm_callbacks not found in nv_rs_drm_init")
        plat_pos = body.find("nv_rs_drm_register_gpu(NV_RS_DRM_PLAT_GPU_ID, NULL);")
        self.assertNotEqual(plat_pos, -1, "fatal tegra_gv11b registration not found in nv_rs_drm_init")
        self.assertLess(plat_pos, cbs_pos,
                        "fatal GV11B registration must run before set_drm_callbacks")
        fallback_pos = body.find("if (count == 0)")
        self.assertNotEqual(fallback_pos, -1, "fallback registration guard not found in nv_rs_drm_init")
        self.assertLess(fallback_pos, cbs_pos,
                        "fatal fallback registration must run before set_drm_callbacks")
        tail = body[cbs_pos:]
        self.assertIn("nv_kms.enumerate_gpus(", tail,
                      "non-fatal GPU enumeration must still run after set_drm_callbacks")
        self.assertNotIn("goto err_", tail,
                         "no fatal error jump may occur after publishing DRM callbacks or nodes")

    def test_platform_gpu_classified_render_only_by_identity(self):
        body = self.register_body
        self.assertIn("nv_dev->render_only = (gpu_id == NV_RS_DRM_PLAT_GPU_ID);", body)
        self.assertIn("if (!nv_rs_drm_kms_enabled(nv_dev))", body)
        self.assertIn("driver_features &= ~(DRIVER_MODESET | DRIVER_ATOMIC);", body)

    def test_remove_drains_drm_before_hw_quiesce_and_guards_commit(self):
        rm_pos = self.ms_remove_body.find("nv_rs_drm_cbs.gpu_remove(gpu_id);")
        q_pos = self.ms_remove_body.find("kms_quiesce_hw_locked(target);")
        self.assertNotEqual(rm_pos, -1)
        self.assertNotEqual(q_pos, -1)
        self.assertLess(rm_pos, q_pos,
                        "gpu_remove must drain DRM commits before kms_quiesce_hw_locked unmaps MMIO")
        lock_pos = self.ms_commit_body.find("mutex_lock(&nv_rs_kms_lock);")
        ret_pos = self.ms_commit_body.find("if (dev->retired)")
        hw_pos = self.ms_commit_body.find("kms_hw_commit_head(dev, commit)")
        self.assertNotEqual(lock_pos, -1)
        self.assertLess(lock_pos, ret_pos)
        self.assertLess(ret_pos, hw_pos)

    def test_drm_open_retries_detached_render_only_slot(self):
        body = self.drm_open_body
        self.assertIn("nv_dev->render_only", body)
        self.assertIn("nv_kms.check_fd_memory(nv_dev->kms_dev)", body)
        self.assertIn("nv_kms.get_gpu_caps(nv_dev->kms_dev, &caps)", body)

    def test_export_dmabuf_rejects_synthetic_parent_and_notify_vblank_checks_retired(self):
        exp = self.export_dmabuf_body
        plat_pos = exp.find("if (nv_dev->plat_dev)")
        call_pos = exp.find("nv_kms.export_dmabuf_sgt_fd(")
        self.assertNotEqual(plat_pos, -1)
        self.assertNotEqual(call_pos, -1)
        self.assertLess(plat_pos, call_pos)

        vb = self.ms_notify_vblank_body
        lock_pos = vb.find("mutex_lock(&nv_rs_kms_lock);")
        ret_pos = vb.find("if (kms_dev->retired)")
        role_pos = vb.find("atomic_cmpxchg(&ev_f->fd_role")
        link_pos = vb.find("list_add_tail(&waiter->link")
        self.assertNotEqual(lock_pos, -1)
        self.assertLess(lock_pos, ret_pos)
        self.assertLess(ret_pos, role_pos)
        self.assertLess(role_pos, link_pos)


class DrmRmInstanceSelection(unittest.TestCase):
    def test_kms_open_for_rm_device_resolves_rm_instance(self):
        src = MODESET_SRC.read_text(encoding="utf-8")
        query_fn = extract_c_function(src, "static int kms_query_rm_device_instance_for_client(")
        find_fn = extract_c_function(src, "static int kms_find_attached_gpu_by_rm_instance(")
        strict_fn = extract_c_function(src, "static int kms_find_device_instance_strict(")
        open_fn = extract_c_function(src, "static int kms_open_for_rm_device(")

        harness = f"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint32_t u32;
#define NV_RS_KMS_MAX_GPUS 32U

struct nv_rs_kms_device {{
    u32 gpu_id;
    u32 h_client;
}};

static bool virtual_display = true;
static u32 mock_reg_count = 0;
static u32 mock_reg_ids[NV_RS_KMS_MAX_GPUS];
static u32 mock_att_count = 0;
static u32 mock_att_ids[NV_RS_KMS_MAX_GPUS];
static u32 mock_att_insts[NV_RS_KMS_MAX_GPUS];
static int mock_open_rc = 0;
static int mock_alloc_root_rc = 0;
static int mock_enum_ctrl_rc = 0;
static int mock_alloc_root_calls = 0;
static int mock_free_calls = 0;
static int mock_close_calls = 0;
static bool mock_shift_on_open = false;
static struct nv_rs_kms_device mock_dev_slots[4];

static u32 kms_enumerate_gpus(u32 *out, u32 max) {{
    u32 n = mock_reg_count < max ? mock_reg_count : max;
    if (n > 0)
        memcpy(out, mock_reg_ids, n * sizeof(u32));
    return n;
}}

static u32 kms_rm_alloc_root(u32 *out_client) {{
    if (mock_alloc_root_rc != 0)
        return (u32)mock_alloc_root_rc;
    mock_alloc_root_calls++;
    *out_client = 0xc0000001U;
    return 0;
}}

static void kms_rm_free(u32 h_root, u32 h_parent, u32 h_old) {{
    (void)h_root;
    (void)h_parent;
    (void)h_old;
    mock_free_calls++;
}}

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 size) {{
    u32 i;
    u32 *words = (u32 *)params;

    (void)h_client;
    (void)h_object;
    if (cmd == 0x00000201U) {{
        assert(size == NV_RS_KMS_MAX_GPUS * sizeof(u32));
        if (mock_enum_ctrl_rc != 0)
            return (u32)mock_enum_ctrl_rc;
        for (i = 0; i < NV_RS_KMS_MAX_GPUS; i++)
            words[i] = (i < mock_att_count) ? mock_att_ids[i] : 0xffffffffU;
        return 0;
    }}
    if (cmd == 0x00000205U) {{
        u32 gpu_id = words[0];
        assert(size == 8 * sizeof(u32));
        for (i = 0; i < mock_att_count; i++) {{
            if (mock_att_ids[i] == gpu_id) {{
                words[2] = mock_att_insts[i];
                return 0;
            }}
        }}
        return 1;
    }}
    return 1;
}}

static int kms_open_device(u32 gpu_id, struct nv_rs_kms_device **out_dev) {{
    if (mock_open_rc != 0)
        return mock_open_rc;
    if (mock_shift_on_open && gpu_id == 0x100U) {{
        /* Simulate RM reassigning instance 0 from 0x100 to 0xffff0000 between lookup and open. */
        mock_att_insts[0] = 1U;
        mock_att_insts[1] = 0U;
        mock_shift_on_open = false;
    }}
    mock_dev_slots[0].gpu_id = gpu_id;
    mock_dev_slots[0].h_client = (gpu_id != 0U && mock_att_count > 0U) ? 0xc1d00001U : 0U;
    *out_dev = &mock_dev_slots[0];
    return 0;
}}

static void kms_close_device(struct nv_rs_kms_device *dev) {{
    if (dev)
        mock_close_calls++;
}}

{query_fn}
{find_fn}
{strict_fn}
{open_fn}

int main(void) {{
    struct nv_rs_kms_device *dev = NULL;

    /* Case 1: Registry [0x100, 0xffff0000], RM attached 0xffff0000 -> 0, 0x100 -> 1. */
    mock_reg_count = 2;
    mock_reg_ids[0] = 0x100U;
    mock_reg_ids[1] = 0xffff0000U;
    mock_att_count = 2;
    mock_att_ids[0] = 0xffff0000U;
    mock_att_insts[0] = 0U;
    mock_att_ids[1] = 0x100U;
    mock_att_insts[1] = 1U;
    mock_open_rc = 0;
    virtual_display = true;
    assert(kms_open_for_rm_device(0U, &dev) == 0 && dev != NULL && dev->gpu_id == 0xffff0000U);
    assert(kms_open_for_rm_device(1U, &dev) == 0 && dev != NULL && dev->gpu_id == 0x100U);

    /* Case 2: Failed RM lookup propagates -EIO (never falls back to gpu_ids[0]). */
    mock_alloc_root_rc = 1;
    assert(kms_open_for_rm_device(0U, &dev) == -EIO);
    mock_alloc_root_rc = 0;
    mock_enum_ctrl_rc = 1;
    assert(kms_open_for_rm_device(0U, &dev) == -EIO);
    mock_enum_ctrl_rc = 0;

    /* Case 3: RM instance shifts between lookup and kms_open_device(): drops stale open and retries. */
    mock_att_count = 2;
    mock_att_ids[0] = 0x100U;
    mock_att_insts[0] = 0U;
    mock_att_ids[1] = 0xffff0000U;
    mock_att_insts[1] = 1U;
    mock_shift_on_open = true;
    mock_close_calls = 0;
    assert(kms_open_for_rm_device(0U, &dev) == 0 && dev != NULL && dev->gpu_id == 0xffff0000U);
    assert(mock_close_calls == 1);

    /* Case 4: Registry [0x100, 0xffff0000], only 0xffff0000 -> 0 attached: rm_device_id=1 -> -ENODEV. */
    mock_att_count = 1;
    mock_att_ids[0] = 0xffff0000U;
    mock_att_insts[0] = 0U;
    dev = &mock_dev_slots[0];
    assert(kms_open_for_rm_device(0U, &dev) == 0 && dev != NULL && dev->gpu_id == 0xffff0000U);
    assert(kms_open_for_rm_device(1U, &dev) == -ENODEV && dev == NULL);

    /* Case 5: Registry [0x100], 0 attached in RM: rm_device_id=0 opens 0x100 / propagates -EBUSY;
     * rm_device_id=1 uses synthetic 0 only when virtual_display=true. */
    mock_reg_count = 1;
    mock_reg_ids[0] = 0x100U;
    mock_att_count = 0;
    assert(kms_open_for_rm_device(0U, &dev) == 0 && dev != NULL && dev->gpu_id == 0x100U);
    mock_open_rc = -EBUSY;
    assert(kms_open_for_rm_device(0U, &dev) == -EBUSY);
    mock_open_rc = 0;
    virtual_display = true;
    assert(kms_open_for_rm_device(1U, &dev) == 0 && dev != NULL && dev->gpu_id == 0U);
    virtual_display = false;
    dev = &mock_dev_slots[0];
    assert(kms_open_for_rm_device(1U, &dev) == 0 && dev == NULL);
    assert(mock_alloc_root_calls == mock_free_calls);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "rm_inst_probe"
            subprocess.run(
                ["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(probe)],
                input=harness,
                text=True,
                check=True,
            )
            subprocess.run([str(probe)], check=True, timeout=15)


class ModesetExportAndOpsAbiTests(unittest.TestCase):
    def test_retired_export_and_deferred_attach_retry(self):
        ms_src = MODESET_SRC.read_text(encoding="utf-8")
        retry_fn = extract_c_function(ms_src, "static void kms_retry_deferred_rm_attach(struct nv_rs_kms_device *dev)\n{")
        check_fn = extract_c_function(ms_src, "static int kms_check_fd_memory(struct nv_rs_kms_device *dev)\n{")
        export_fn = extract_c_function(ms_src, "static int kms_export_memory_fd(struct nv_rs_kms_device *dev,\n")

        harness = f"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define NV_KMS_H_DEVICE 0x00080001U
struct nv_rs_kms_memory {{ u32 rm_mem_handle; u8 is_vidmem; void *pages; u32 page_count; }};
struct nv_rs_kms_mem_entry {{ struct nv_rs_kms_memory mem; }};
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

struct nv_rs_kms_device {{
    u32 gpu_id;
    u32 h_client;
    bool retired;
    bool rm_open;
    bool rm_client_ready;
    bool render_only_soc;
}};

static int nv_rs_kms_open_lock = 0;
static int nv_rs_kms_lock = 0;
static void mutex_lock(int *m) {{ (*m)++; }}
static void mutex_unlock(int *m) {{ assert(*m > 0); (*m)--; }}

static bool kms_is_render_only_soc(const struct nv_rs_kms_device *d) {{ return d->render_only_soc; }}
static int nv_rs_drm_fd_memory_errno(int has_client, int render_only_soc) {{
    return (render_only_soc && !has_client) ? -EOPNOTSUPP : 0;
}}

static bool mock_attach_succeeds = false;
static u32 mock_attach_calls = 0;
static u32 mock_export_ctrl_calls = 0;
static int kms_try_attach_rm_locked(struct nv_rs_kms_device *dev) {{
    mock_attach_calls++;
    assert(nv_rs_kms_open_lock == 1);
    if (!dev->retired && dev->render_only_soc && !dev->rm_open && dev->h_client == 0U && mock_attach_succeeds) {{
        dev->rm_open = true;
        dev->rm_client_ready = true;
        dev->h_client = 0xc1d00009U;
        return 0;
    }}
    return mock_attach_succeeds ? 0 : -EAGAIN;
}}
static int kms_attach_sysmem_rm_handle(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {{
    (void)d; e->mem.rm_mem_handle = 0x5555U; return 0;
}}
static u32 kms_rm_control(u32 hc, u32 ho, u32 cmd, void *p, u32 sz) {{
    (void)hc; (void)ho; (void)p; (void)sz;
    assert(cmd == 0x00003d05U);
    assert(nv_rs_kms_open_lock == 1);
    mock_export_ctrl_calls++;
    return 0;
}}

{retry_fn}
{check_fn}
{export_fn}

int main(void) {{
    struct nv_rs_kms_mem_entry e = {{ .mem = {{ .rm_mem_handle = 0x42U }} }};
    struct nv_rs_kms_device dev = {{ .gpu_id = 0x10U, .render_only_soc = true }};

    /* 1) Detached SoC fails check_fd_memory and export_memory_fd cleanly without RM export. */
    assert(kms_check_fd_memory(&dev) == -EOPNOTSUPP);
    assert(kms_export_memory_fd(&dev, &e.mem, 7U) == -EOPNOTSUPP);
    assert(mock_attach_calls == 2U && mock_export_ctrl_calls == 0U);

    /* 2) Once transient attach succeeds, check_fd_memory attaches and does not re-attach twice. */
    mock_attach_succeeds = true;
    assert(kms_check_fd_memory(&dev) == 0);
    assert(dev.h_client == 0xc1d00009U && dev.rm_open && mock_attach_calls == 3U);
    assert(kms_check_fd_memory(&dev) == 0);
    assert(mock_attach_calls == 3U);
    assert(kms_export_memory_fd(&dev, &e.mem, 7U) == 0 && mock_export_ctrl_calls == 1U);

    /* 3) Retired GV11B with h_client cleared NEVER falls through to synthetic 0 success! */
    dev.retired = true;
    dev.h_client = 0U;
    dev.rm_open = false;
    assert(kms_check_fd_memory(&dev) == -ENODEV);
    assert(kms_export_memory_fd(&dev, &e.mem, 7U) == -ENODEV);
    assert(mock_export_ctrl_calls == 1U);
    assert(nv_rs_kms_open_lock == 0 && nv_rs_kms_lock == 0);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "export_probe"
            subprocess.run(
                ["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(probe)],
                input=harness,
                text=True,
                check=True,
            )
            subprocess.run([str(probe)], check=True, timeout=15)

    def test_legacy_get_ops_preserves_prefix_abi(self):
        ms_src = MODESET_SRC.read_text(encoding="utf-8")
        abi_src = ABI_HDR.read_text(encoding="utf-8")
        ops_struct = extract_c_function(abi_src, "struct nv_rs_kms_ops {") + ";"
        fill_fn = extract_c_function(ms_src, "static void kms_fill_legacy_ops(")
        get_ops_fn = extract_c_function(ms_src, "int nv_rs_kms_get_ops(")
        get_checked_fn = extract_c_function(ms_src, "int nv_rs_kms_get_ops_checked(")

        harness = f"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;
struct sg_table; struct module; struct nv_rs_kms_device; struct nv_rs_kms_gpu_caps;
struct nv_rs_kms_connector_info; struct nv_rs_kms_memory; struct nv_rs_kms_head_commit;
struct nv_rs_kms_mode_timings; struct nv_rs_kms_semsurf; struct nv_rs_kms_semsurf_waiter;
struct nv_rs_kms_drm_callbacks;
typedef void (*nv_rs_kms_semsurf_cb_t)(void *ctx);
#define EXPORT_SYMBOL(x)

{ops_struct}

static u32 kms_enumerate_gpus(u32 *g, u32 m) {{ (void)g;(void)m; return 0; }}
static int kms_set_drm_callbacks(const struct nv_rs_kms_drm_callbacks *c) {{ (void)c; return 0; }}
static int kms_open_device(u32 g, struct nv_rs_kms_device **o) {{ (void)g;(void)o; return 0; }}
static void kms_close_device(struct nv_rs_kms_device *d) {{ (void)d; }}
static int kms_get_gpu_caps(struct nv_rs_kms_device *d, struct nv_rs_kms_gpu_caps *o) {{ (void)d;(void)o; return 0; }}
static int kms_query_connectors(struct nv_rs_kms_device *d, struct nv_rs_kms_connector_info *o, u32 m, u32 *c) {{ (void)d;(void)o;(void)m;(void)c; return 0; }}
static int kms_get_edid(struct nv_rs_kms_device *d, u32 dp, u8 *b, u32 l, u32 *ol) {{ (void)d;(void)dp;(void)b;(void)l;(void)ol; return 0; }}
static struct nv_rs_kms_memory *kms_alloc_memory(struct nv_rs_kms_device *d, u64 s, u8 bl, u8 co, u32 fl) {{ (void)d;(void)s;(void)bl;(void)co;(void)fl; return NULL; }}
static struct nv_rs_kms_memory *kms_import_memory(struct nv_rs_kms_device *d, u64 h, u64 s) {{ (void)d;(void)h;(void)s; return NULL; }}
static struct nv_rs_kms_memory *kms_import_memory_fd(struct nv_rs_kms_device *d, u32 f, u64 s, u8 iv) {{ (void)d;(void)f;(void)s;(void)iv; return NULL; }}
static int kms_export_memory(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m, u64 *o) {{ (void)d;(void)m;(void)o; return 0; }}
static int kms_export_memory_fd(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m, u32 f) {{ (void)d;(void)m;(void)f; return 0; }}
static int kms_export_dmabuf_sgt_fd(struct nv_rs_kms_device *d, const struct sg_table *s, u64 sz, u32 f, void (*rf)(void *), void *rp, struct module *ro) {{ (void)d;(void)s;(void)sz;(void)f;(void)rf;(void)rp;(void)ro; return 0; }}
static void kms_free_memory(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m) {{ (void)d;(void)m; }}
static int kms_commit_head(struct nv_rs_kms_device *d, const struct nv_rs_kms_head_commit *c) {{ (void)d;(void)c; return 0; }}
static int kms_validate_mode(struct nv_rs_kms_device *d, u32 dp, u32 ct, u32 si, const struct nv_rs_kms_mode_timings *m, u32 ff) {{ (void)d;(void)dp;(void)ct;(void)si;(void)m;(void)ff; return 0; }}
static int kms_enable_vblank(struct nv_rs_kms_device *d, u32 h) {{ (void)d;(void)h; return 0; }}
static void kms_disable_vblank(struct nv_rs_kms_device *d, u32 h) {{ (void)d;(void)h; }}
static int kms_get_crc32(struct nv_rs_kms_device *d, u32 h, u32 *c, u32 *r, u32 *o) {{ (void)d;(void)h;(void)c;(void)r;(void)o; return 0; }}
static struct nv_rs_kms_semsurf *kms_semsurf_create(struct nv_rs_kms_device *d, u64 s) {{ (void)d;(void)s; return NULL; }}
static struct nv_rs_kms_semsurf *kms_semsurf_import(struct nv_rs_kms_device *d, u32 rc, u32 ro, u64 s) {{ (void)d;(void)rc;(void)ro;(void)s; return NULL; }}
static void kms_semsurf_destroy(struct nv_rs_kms_device *d, struct nv_rs_kms_semsurf *ss) {{ (void)d;(void)ss; }}
static u64 kms_semsurf_read(struct nv_rs_kms_semsurf *ss, u64 i) {{ (void)ss;(void)i; return 0; }}
static int kms_semsurf_signal(struct nv_rs_kms_semsurf *ss, u64 i, u64 v) {{ (void)ss;(void)i;(void)v; return 0; }}
static int kms_semsurf_register_waiter(struct nv_rs_kms_semsurf *ss, u64 i, u64 wv, nv_rs_kms_semsurf_cb_t cb, void *ctx, struct nv_rs_kms_semsurf_waiter **ow) {{ (void)ss;(void)i;(void)wv;(void)cb;(void)ctx;(void)ow; return 0; }}
static bool kms_semsurf_cancel_waiter(struct nv_rs_kms_semsurf *ss, struct nv_rs_kms_semsurf_waiter *w) {{ (void)ss;(void)w; return false; }}
static int kms_grant_permissions(struct nv_rs_kms_device *d, u64 id, s32 fd, u32 dp, u32 t) {{ (void)d;(void)id;(void)fd;(void)dp;(void)t; return 0; }}
static int kms_revoke_permissions(struct nv_rs_kms_device *d, u64 id, u32 dp, u32 t) {{ (void)d;(void)id;(void)dp;(void)t; return 0; }}
static void kms_release_issuer_permissions(u64 id) {{ (void)id; }}
static int kms_check_fd_memory(struct nv_rs_kms_device *d) {{ (void)d; return 0; }}

{fill_fn}
{get_ops_fn}
{get_checked_fn}

int main(void) {{
    struct {{
        u8 legacy[offsetof(struct nv_rs_kms_ops, check_fd_memory)];
        uintptr_t sentinel;
    }} legacy_buf;
    struct nv_rs_kms_ops ops;

    legacy_buf.sentinel = (uintptr_t)0xdeadbeefU;
    assert(nv_rs_kms_get_ops((struct nv_rs_kms_ops *)&legacy_buf) == 0);
    assert(legacy_buf.sentinel == (uintptr_t)0xdeadbeefU);
    assert(nv_rs_kms_get_ops_checked(&ops, sizeof(ops) - 1U) == -EINVAL);
    memset(&ops, 0, sizeof(ops));
    assert(nv_rs_kms_get_ops_checked(&ops, sizeof(ops)) == 0);
    assert(ops.check_fd_memory == kms_check_fd_memory);
    assert(ops.export_memory_fd == kms_export_memory_fd);
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "ops_abi_probe"
            subprocess.run(
                ["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(probe)],
                input=harness,
                text=True,
                check=True,
            )
            subprocess.run([str(probe)], check=True, timeout=15)


if __name__ == "__main__":
    unittest.main()
