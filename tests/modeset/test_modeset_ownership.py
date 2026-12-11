#!/usr/bin/env python3
"""Source-level pins for the nvidia-modeset/nvidia-drm teardown ownership contract (PR 1009 review F1-F5).

Each test fails on the pre-fix code. They pin structure only; failure injection is covered by the
VM guest runs.
"""
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
M = (ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c").read_text()
D = (ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c").read_text()
ABI = (ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h").read_text()


def body(src, name):
    m = re.search(r"\n(?:static )?[\w \*]+\b%s\([^;{]*\)\n\{.*?\n\}\n" % re.escape(name), src, re.S)
    assert m, name
    return m.group(0)


class ModesetOwnership(unittest.TestCase):
    def test_f5_failed_root_free_rejoins(self):
        b = body(M, "kms_quiesce_scanout")
        self.assertNotIn("dev->retired = false", b)  # failed free: no rejoin of a partly freed root
        # The RM free RPC must not run under the global lock.
        self.assertLess(b.index("mutex_unlock(&nv_rs_kms_lock);\n\t\tif (kms_free_root(h"), b.index("kms_free_root(h"))

    def test_r2_abandon_refuses_shared_and_hides_session(self):
        b = body(M, "kms_abandon_device")
        self.assertIn("dev->refcount > 1U", b)
        self.assertIn("-EBUSY", b)
        self.assertIn("dev->retired = true", b)
        self.assertIn("kms_detach_callbacks(dev)", b)
        self.assertIn("kms_detach_callbacks(left)", M)  # module exit sweeps leaked devices

    def test_r2_open_refuses_live_root_and_pending_root(self):
        b = body(M, "kms_open_device")
        self.assertIn("existing->h_client != 0", b)
        self.assertIn("&nv_rs_kms_pending_roots", b)
        self.assertEqual(b.count("return -EBUSY"), 2)  # bounded-wait timeout + leaked root (F4)
        self.assertIn("flush_delayed_work(&nv_rs_kms_root_retry_work)", b)  # bounded wait first

    def test_r4_abandoned_session_fails_fast(self):
        b = body(M, "kms_open_device")
        self.assertIn("i = NV_RS_KMS_OPEN_BUSY_TRIES", b)

    def test_r2_retry_rpc_outside_lock_with_cap(self):
        b = body(M, "kms_retry_pending_roots")
        self.assertLess(b.index("mutex_unlock(&nv_rs_kms_lock);"), b.index("kms_free_root(h)"))
        self.assertIn("root_retries", b)

    def test_r2_every_flip_has_an_iso_source(self):
        b = body(M, "kms_hw_commit_head")
        self.assertIn("rm_ctxdma_handle == 0", b[:b.index("Reserve Window pushbuffer")])

    def test_r2_retained_entry_not_importable(self):
        b = body(M, "kms_free_memory")
        self.assertIn("entry->exported = false", b)

    def test_r2_abi_op_appended_last(self):
        tail = ABI[ABI.index("release_issuer_permissions"):]
        self.assertIn("abandon_device", tail)
        self.assertIn("quiesce_scanout", tail)
        self.assertNotIn("detach_callbacks", ABI)

    def test_r2_core_confirm_shared(self):
        b = body(M, "kms_hw_commit_head")
        self.assertEqual(b.count("kms_confirm_core_idle(dev, core_ctrl)"), 3)
        self.assertNotIn("l0=0", M)

    def test_r2_hdmi_packet_retry_capped(self):
        self.assertIn("hdmi_pkt_tries < NVDISP_HDMI_PKT_MAX_TRIES", body(M, "kms_hw_commit_head"))

    def test_f4_surfaces_freed_after_root(self):
        close = body(M, "kms_close_device")
        self.assertNotIn("kms_free_memory_entry", close)
        rel = body(M, "kms_release_dev_backing")
        self.assertIn("kms_free_memory_entry(dev, entry)", rel)
        self.assertIn("if (kms_rm_free(", body(M, "kms_free_memory_entry"))

    def test_r3_closing_session_stays_listed_until_root_outcome(self):
        b = body(M, "kms_close_device")
        pre = b[:b.index("kms_detach_callbacks(dev)")]
        self.assertNotIn("list_del_init(&dev->link)", pre)
        self.assertIn("dev->retired = true", pre)
        self.assertIn("list_move_tail(&dev->link, &nv_rs_kms_pending_roots)", b)

    def test_f4_failed_handle_free_retains_entry(self):
        b = body(M, "kms_free_memory")
        self.assertIn("if (!kms_free_memory_entry(dev, entry))", b)
        self.assertIn("list_add_tail(&entry->link, &dev->mem_list)", b)

    def test_f2_abandon_device_exported_and_shared(self):
        self.assertIn("abandon_device", ABI)
        self.assertIn("out_ops->abandon_device", M)
        self.assertIn("kms_detach_callbacks(dev);", body(M, "kms_close_device"))

    def test_f3_primary_addr_zero_rejected_before_hw(self):
        b = body(M, "kms_hw_commit_head")
        self.assertNotIn("out_cursor_imm", b)
        self.assertLess(b.index("return -EINVAL"), b.index("nvdisp_pb_make_room(win_ctrl, &dev->win_pb[head], &dev->win_put[head], 256U)"))

    def test_f3_cursor_fast_path_waits_idle(self):
        b = body(M, "kms_hw_commit_head")
        i = b.index("Fast Core update for cursor")
        self.assertIn("kms_confirm_core_idle(dev, core_ctrl)", b[i:i + 3500])

    def test_f6_min_frame_idle_programmed_once(self):
        # Stock (nvkms-evo3.c:1492) writes it once per raster programming.
        self.assertEqual(body(M, "kms_hw_commit_head").count("NVDISP_HEAD_SET_MIN_FRAME_IDLE"), 1)
        self.assertEqual(M.count("#define NVDISP_HEAD_SET_MIN_FRAME_IDLE"), 1)

    def test_f3_close_shuts_heads_before_freeing(self):
        b = body(M, "kms_close_device")
        self.assertLess(b.index("kms_shutdown_heads(dev)"), b.index("iounmap"))
        self.assertLess(b.index("kms_shutdown_heads(dev)"), b.index("kms_free_root"))
        # Not confirmed idle: return with root and backing retained.
        self.assertIn("return;", b[b.index("!kms_shutdown_heads(dev)"):b.index("iounmap")])
        h = body(M, "kms_shutdown_heads")
        self.assertIn("hw_active", h)
        self.assertIn("hw_disable_pending", h)

    def test_f5_invalid_client_counts_as_freed(self):
        self.assertIn("NV_RS_KMS_ERR_INVALID_CLIENT 0x23U", M)
        self.assertIn("st == NV_RS_KMS_ERR_INVALID_CLIENT", body(M, "kms_free_root"))
        for fn in ("kms_close_device", "kms_retry_pending_roots", "kms_quiesce_scanout"):
            b = body(M, fn)
            self.assertIn("kms_free_root(", b)
            self.assertNotIn("kms_rm_free(h, 0, h)", b)
            self.assertNotIn("kms_rm_free(dev->h_client, 0, dev->h_client)", b)

    def test_f2_alloc_device_reports_busy_open(self):
        self.assertIn("int *err", M[M.index("kms_open_for_rm_device("):][:120])
        b = body(M, "nv_rs_modeset_alloc_device")
        self.assertIn("open_err == -EBUSY", b)
        self.assertIn("return -EBUSY", b)

    def test_f4_leaked_root_blocks_reload_open(self):
        N = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        E = (ROOT / "kernel-open/nvidia/modeset_iface_exports.c").read_text()
        self.assertIn("EXPORT_SYMBOL(nv_rs_modeset_leak_gpu)", E)
        self.assertIn("display_leaked = true", body(N, "nv_rs_modeset_leak_gpu"))
        o = body(N, "nv_rs_rmapi_kernel_open_gpu")
        self.assertLess(o.index("display_leaked"), o.index("runtime_start_users"))
        self.assertIn("return -EBUSY", o)
        self.assertIn("display_leaked = false", N)  # re-registered node starts clean
        self.assertIn("kms_mark_gpu_leaked(left)", M)  # exit sweep
        self.assertIn("kms_mark_gpu_leaked(dev)", body(M, "kms_retry_pending_roots"))
        self.assertIn("rc == -EBUSY", body(M, "kms_open_device"))

    def test_f5_removed_gpu_stops_pending_retries(self):
        b = body(M, "kms_retry_pending_roots")
        self.assertIn("!kms_gpu_present(dev->gpu_id)", b)
        self.assertIn("list_del_init(&dev->link)", b[b.index("kms_gpu_present"):])

    def test_r5_f1_failed_head_shutdown_is_retried(self):
        c = body(M, "kms_close_device")
        blk = c[c.index("!kms_shutdown_heads(dev)"):c.index("iounmap")]
        self.assertIn("heads_pending = true", blk)
        self.assertIn("&nv_rs_kms_pending_roots", blk)
        self.assertIn("queue_delayed_work", blk)
        r = body(M, "kms_retry_pending_roots")
        self.assertIn("kms_shutdown_heads(dev)", r)
        self.assertLess(r.index("kms_shutdown_heads(dev)"), r.index("kms_free_root(h)"))
        self.assertLess(r.index("mutex_unlock(&nv_rs_kms_lock);\n\t\t\theads_ok"),
                        r.index("kms_shutdown_heads(dev)"))  # RPC outside the lock

    def test_r5_f8_cursor_disable_confirms_idle(self):
        i = M.index("kms_hw_push_cursor_core(kms_dev, 0x2000U + req[2]")
        blk = M[i:i + 900]
        self.assertIn("kms_confirm_core_idle(kms_dev, core_ctrl)", blk)
        self.assertLess(blk.index("kms_confirm_core_idle"), blk.index("cursor_surface_handle = 0"))

    def test_r5_f9_lut_unwind_keeps_vram_on_failed_free(self):
        i = M.index("bool lut_freed = true;")
        blk = M[i:i + 900]
        self.assertIn("identity_lut_vram_token = lut_va.token", blk)


class DrmOwnership(unittest.TestCase):
    def test_f1_abandoned_root_free_keeps_pins(self):
        b = body(D, "nv_rs_drm_quiesce_crtcs")
        self.assertIn("if (nv_dev->scanout_abandoned)", b)
        self.assertIn("nv_dev->scanout_abandoned = true", b)
        tail = b[b.index("scanout_abandoned = true"):]
        self.assertNotIn("nv_rs_crtc_swap_active_fbs_locked", tail.split("return")[0])

    def test_f1_abandoned_devices_leave_retry_list(self):
        self.assertIn("force || nv_dev->scanout_abandoned", body(D, "nv_rs_drm_teardown_run"))

    def test_f2_every_leak_arm_detaches_callbacks(self):
        self.assertIn("nv_kms.abandon_device", body(D, "nv_rs_drm_leak_device"))
        self.assertIn("nv_rs_drm_leak_device(nv_dev)", body(D, "nv_rs_drm_teardown_run"))
        self.assertIn("nv_rs_drm_leak_device(found)", body(D, "nv_rs_drm_cb_gpu_remove"))

    def test_f2_busy_register_is_retried_bounded(self):
        self.assertIn("nv_rs_drm_schedule_busy_retry()", body(D, "nv_rs_drm_cb_gpu_probe"))
        self.assertIn("nv_rs_drm_schedule_busy_retry()", body(D, "nv_rs_drm_init"))
        r = body(D, "nv_rs_drm_busy_retry_fn")
        self.assertIn("NV_RS_DRM_BUSY_RETRIES", r)
        e = body(D, "nv_rs_drm_exit")
        self.assertLess(e.index("nv_rs_drm_exiting = true"),
                        e.index("cancel_delayed_work_sync(&nv_rs_drm_busy_retry_work)"))

    def test_r5_f3_busy_retry_queued_only_before_exit(self):
        q = body(D, "nv_rs_drm_queue_busy_retry")
        self.assertIn("mutex_lock(&nv_rs_drm_reg_lock)", q)
        self.assertLess(q.index("nv_rs_drm_exiting"), q.index("mod_delayed_work"))
        self.assertNotIn("schedule_delayed_work(&nv_rs_drm_busy_retry_work", D)

    def test_r6_f10_teardown_retry_backs_off(self):
        b = body(D, "nv_rs_drm_teardown_run")
        self.assertIn("nv_rs_drm_teardown_passes", b)
        self.assertIn("1000U", b)

    def test_r6_f5_enumeration_failure_is_not_removal(self):
        self.assertIn("-ENOMEM", body(M, "kms_enumerate_gpus_err"))
        g = body(M, "kms_gpu_present")
        self.assertIn("kms_enumerate_gpus_err", g)
        self.assertIn("return true", g[g.index("kms_enumerate_gpus_err"):])
        self.assertIn("count == 0", body(D, "nv_rs_drm_busy_retry_fn"))

    def test_r5_f4_atomic_check_matches_commit_predicate(self):
        b = body(D, "nv_rs_fb_has_scanout_source")
        self.assertIn("0xc97eU", b)
        self.assertIn("rm_ctxdma_handle", b)
        self.assertIn("is_vidmem", b)        # C97E+: DRM supplies an address for VRAM only
        self.assertIn("reserved & 1U", b)    # virtual/headless: commit reads no surface
        self.assertIn("caps->reserved", body(M, "kms_get_gpu_caps").replace("out_caps->reserved", "caps->reserved"))

    def test_r5_f2_quiesce_retries_core_timeout(self):
        self.assertIn("qrc != -EBUSY && qrc != -ETIMEDOUT", body(D, "nv_rs_drm_quiesce_crtcs"))

    def test_f3_active_crtc_requires_primary(self):
        self.assertIn("drm_plane_mask(crtc->primary)", body(D, "nv_rs_crtc_atomic_check"))

    def test_r7_caps_refreshed_after_connector_query(self):
        # reserved bit 0 depends on has_physical_connectors, which query_connectors sets.
        q = D.rindex("nv_kms.query_connectors(")
        self.assertIn("nv_kms.get_gpu_caps(", D[q:q + 900])


if __name__ == "__main__":
    unittest.main()
