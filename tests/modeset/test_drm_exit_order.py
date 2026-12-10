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
import unittest
from pathlib import Path

SRC = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MODESET = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def function_body(src, name):
    m = re.search(rf"\n(?:static )?(?:void|int) (?:__exit |__init )?{name}\(void\)\n\{{(.*?)\n\}}", src, re.S)
    return m.group(1) if m else None


class DrmExitOrder(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.body = function_body(SRC.read_text(), "nv_rs_drm_exit")

    def test_exit_found(self):
        self.assertIsNotNone(self.body)

    def test_heads_shut_down_before_callbacks_disconnect(self):
        body = self.body or ""
        shutdown = body.find("drm_atomic_helper_shutdown(")
        disconnect = body.find("set_drm_callbacks(NULL)")
        self.assertNotEqual(disconnect, -1, "set_drm_callbacks(NULL) not found")
        self.assertNotEqual(shutdown, -1, "no drm_atomic_helper_shutdown() in nv_rs_drm_exit")
        self.assertLess(shutdown, disconnect,
                        "heads must be shut down while the vblank callback is still connected")

    def test_shutdown_not_under_list_lock(self):
        # nv_rs_drm_cb_vblank() takes nv_rs_drm_list_lock to deliver the vblanks the shutdown
        # commit waits for, so the shutdown itself must run with that lock dropped.
        body = self.body or ""
        shutdown = body.find("drm_atomic_helper_shutdown(")
        before = body[:shutdown]
        self.assertEqual(before.count("mutex_lock(&nv_rs_drm_list_lock)"),
                         before.count("mutex_unlock(&nv_rs_drm_list_lock)"))

    def test_devices_pinned_across_shutdown(self):
        body = self.body or ""
        self.assertIn("drm_dev_get(", body)
        self.assertIn("drm_dev_put(", body)


class DrmTeardownRetention(unittest.TestCase):
    """A timed-out Window update and a failed teardown disable must keep the fbs pinned."""

    @classmethod
    def setUpClass(cls):
        cls.src = SRC.read_text()

    def test_timeout_pins_every_kicked_off_fb(self):
        src = self.src
        # Both the flush failure arm and the deferred retry arm pin the fbs on -ETIMEDOUT,
        # and the old "move pending -> single in-flight slot" hand-off (which a newer flush
        # could bypass) is gone.
        self.assertEqual(src.count("nv_rs_crtc_hold_inflight_locked(nv_crtc,"), 3)
        self.assertNotIn("inflight_primary_fb", src)

    def test_gpu_remove_never_defers_hw_retry_after_pci_removal(self):
        # PCI access is retired as soon as the remove callback returns, so a failed
        # quiesce must keep the device and its fb pins (leak) rather than queue a
        # retry worker that would touch display MMIO on a dead BAR.
        m = re.search(r"\nstatic void nv_rs_drm_cb_gpu_remove\(.*?\n\}", self.src, re.S)
        self.assertIsNotNone(m)
        body = m.group(0)
        self.assertNotIn("nv_rs_drm_quiesce_or_defer", body)
        self.assertIn("nv_rs_drm_quiesce_crtcs(found)", body)
        # the list-ownership reference is dropped only when quiesce succeeded
        self.assertRegex(body, r"if \(done\) \{\s*drm_dev_put\(dev\);[^}]*\} else \{[^}]*pr_err")

    def test_inflight_nodes_reserved_before_kickoff(self):
        src = self.src
        # hold_inflight no longer allocates (no leak-on-ENOMEM path) and takes a spare.
        hold = re.search(r"\nstatic void nv_rs_crtc_hold_inflight_locked\(.*?\n\}", src, re.S)
        self.assertIsNotNone(hold)
        self.assertNotIn("kzalloc", hold.group(0))
        self.assertNotIn("pinning fb permanently", src)
        # every commit_head caller that can pin reserves first and only submits when it did.
        for fn in ("nv_rs_crtc_flip_retry_fn", "nv_rs_crtc_atomic_flush"):
            body = re.search(rf"\nstatic void {fn}\(.*?\n\}}", src, re.S).group(0)
            reserve = body.find("nv_rs_inflight_reserve(")
            commit = body.find("nv_kms.commit_head(")
            self.assertNotEqual(reserve, -1, fn)
            self.assertLess(reserve, commit, f"{fn}: reserve must precede kickoff")
            self.assertIn("nv_rs_inflight_unreserve(", body, fn)

    def test_every_post_reservation_failure_pins_not_only_etimedout(self):
        # A Core completion wait fails with -EBUSY AFTER the cursor was submitted.
        for fn in ("nv_rs_crtc_flip_retry_fn", "nv_rs_crtc_atomic_flush"):
            body = re.search(rf"\nstatic void {fn}\(.*?\n\}}", self.src, re.S).group(0)
            self.assertNotRegex(
                body, r"if \(rc == -ETIMEDOUT\) \{\s*nv_rs_crtc_hold_inflight_locked", fn)
            self.assertRegex(body, r"if \(reserved\) \{\s*nv_rs_crtc_hold_inflight_locked", fn)

    def test_primary_without_scanout_source_rejected_in_atomic_check(self):
        src = self.src
        self.assertIn("static bool nv_rs_fb_has_scanout_source(", src)
        chk = re.search(r"\nstatic int nv_rs_plane_atomic_check\(.*?\n\}", src, re.S).group(0)
        self.assertRegex(chk, r"DRM_PLANE_TYPE_PRIMARY &&\s*!nv_rs_fb_has_scanout_source\(")
        tail = chk[chk.index("nv_rs_fb_has_scanout_source("):]
        self.assertIn("return -EINVAL", tail)

    def test_no_unreachable_deferred_teardown_machinery(self):
        # The retry worker could never be scheduled (exit has exiting=true, gpu_remove handles its
        # own device), so it is gone; a failed quiesce keeps the device and its pins (leak).
        for gone in ("nv_rs_drm_teardown_work", "nv_rs_drm_teardown_run",
                     "nv_rs_drm_quiesce_or_defer", "teardown_link"):
            self.assertNotIn(gone, self.src)
        body = re.search(r"\nstatic void nv_rs_drm_destroy_device\(.*?\n\}", self.src, re.S).group(0)
        self.assertRegex(body, r"if \(nv_rs_drm_quiesce_crtcs\(nv_dev\)\)\s*drm_dev_put\(nv_dev->dev\);\s*else")
        self.assertIn("leaking drm device", body)

    def test_kms_ops_handoff_is_size_checked(self):
        self.assertIn("nv_rs_kms_get_ops(&nv_kms, sizeof(nv_kms))", self.src)


class KmsSessionRetirement(unittest.TestCase):
    """A session retained after a failed quiesce must not be handed to a new opener."""

    @classmethod
    def setUpClass(cls):
        cls.src = MODESET.read_text()

    def test_open_skips_retired_sessions(self):
        m = re.search(r"\nstatic int kms_open_device\(.*?\n\}", self.src, re.S)
        self.assertIsNotNone(m)
        self.assertRegex(m.group(0), r"existing->refcount > 0 &&\s*!existing->retired")

    def test_quiesce_marks_session_retired_under_lock(self):
        m = re.search(r"\nstatic int kms_quiesce_scanout\(.*?\n\}", self.src, re.S)
        self.assertIsNotNone(m)
        self.assertRegex(m.group(0), r"mutex_lock\(&nv_rs_kms_lock\);\s*dev->retired = true;")

    def test_retired_is_a_device_field(self):
        self.assertRegex(self.src, r"bool retired;")


def func(src, name):
    m = re.search(rf"\nstatic (?:int|void|bool) {name}\(.*?\n\}}", src, re.S)
    assert m, name
    return m.group(0)


class KmsCommitScanoutContract(unittest.TestCase):
    """rc 0 from kms_hw_commit_head must mean the old surface is no longer scanned."""

    @classmethod
    def setUpClass(cls):
        cls.src = MODESET.read_text()
        cls.commit = func(cls.src, "kms_hw_commit_head")

    def test_unscannable_blackwell_primary_rejected_before_any_submission(self):
        c = self.commit
        self.assertNotIn("out_cursor_imm", c)
        reject = c.find("if (paddr == 0ULL)")
        self.assertNotEqual(reject, -1)
        self.assertIn("return -EINVAL", c[reject:reject + 60])
        self.assertLess(reject, c.find("nvdisp_pb_make_room(win_ctrl, &dev->win_pb[head], &dev->win_put[head], 256U)"))
        self.assertLess(reject, c.find("/* 1. Full Core modeset"))

    def test_active_crtc_without_primary_detaches_window(self):
        c = self.commit
        self.assertRegex(c, r"\} else if \(hs->hw_scanout_live && dev->win_ready\[head\]")
        branch = c[c.index("} else if (hs->hw_scanout_live"):c.index("/* 3. Update CursorImm")]
        self.assertIn("NVDISP_WIN_SET_SURF_LO_ISO0, 0U", branch)
        self.assertIn("NVDISP_WIN_SET_CTX_DMA_ISO0, 0U", branch)
        self.assertIn("return -ETIMEDOUT", branch)
        self.assertLess(branch.index("return -ETIMEDOUT"), branch.index("hw_scanout_live = false"))

    def test_scanout_live_tracks_kickoff_and_disable(self):
        c = self.commit
        flip = c[c.index("NVDISP_WIN_SET_CONTROL"):]
        self.assertLess(flip.index("nvdisp_pb_kickoff(win_ctrl"), flip.index("hw_scanout_live = true"))
        self.assertLess(flip.index("hw_scanout_live = true"), flip.index("win_try < 3U"))
        disable = c[:c.index("cur_handle_id = commit->cursor_mem")]
        self.assertIn("hs->hw_scanout_live = false;", disable)

    def test_cursor_only_update_waits_for_core_idle_before_caching(self):
        c = self.commit
        fast = c[c.index("} else if (cursor_changed) {"):c.index("hw_hdmi_pkt_tries < 3U")]
        wait = fast.index("nvdisp_pb_wait_idle(core_ctrl")
        self.assertIn("kms_wait_core_idle_gsp(dev)", fast)
        self.assertIn("return -EBUSY", fast)
        self.assertLess(wait, fast.index("hs->hw_cursor_handle_id = cur_handle_id"))


class KmsCloseOrdering(unittest.TestCase):
    """Nothing the display channels can fetch from is released before the root FREE succeeds."""

    @classmethod
    def setUpClass(cls):
        cls.src = MODESET.read_text()

    def test_root_free_precedes_resource_release(self):
        close = func(self.src, "kms_close_device")
        self.assertNotIn("nv_rs_modeset_dma_free", close)
        self.assertNotIn("kms_free_memory_entry", close)
        self.assertNotIn("nv_rs_modeset_close_gpu", close)
        free = close.index("kms_rm_free(dev->h_client, 0, dev->h_client) != 0U")
        self.assertIn("nv_rs_kms_pending_roots", close[free:close.index("kms_finish_close(dev);")])
        self.assertLess(free, close.index("kms_finish_close(dev);"))

    def test_finish_close_releases_pages_pushbuffers_and_gpu(self):
        fin = func(self.src, "kms_finish_close")
        for need in ("kms_free_memory_entry", "nv_rs_modeset_dma_free(&dev->core_pb)",
                     "nv_rs_modeset_close_gpu", "kfree(dev)"):
            self.assertIn(need, fin)

    def test_retry_finishes_only_after_free_and_leaks_on_forced_exit(self):
        retry = func(self.src, "kms_retry_pending_roots")
        self.assertIn("kms_finish_close(dev)", retry)
        self.assertNotIn("kfree(dev)", retry)  # forced exit leaks the whole session
        self.assertIn("leaking display session", retry)
        # finish runs outside nv_rs_kms_lock (it may sleep in close_gpu)
        self.assertLess(retry.index("mutex_unlock(&nv_rs_kms_lock)"), retry.index("kms_finish_close(dev)"))
        self.assertNotIn("kms_retry_pending_roots_locked", self.src)


class KmsIdleQueryAndAbi(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.src = MODESET.read_text()
        cls.hdr = (MODESET.parent / "nv_rs_kms_abi.h").read_text()

    def test_unsupported_channel_state_query_is_not_busy(self):
        idle = func(self.src, "kms_wait_core_idle_gsp")
        self.assertRegex(idle, r"return st == 0x56U \|\| st == 0x22U;")

    def test_hdmi_packet_resends_are_bounded(self):
        self.assertIn("hs->hw_hdmi_pkt_tries < 3U", self.src)
        self.assertIn("hs->hw_hdmi_pkt_tries = 0;", self.src)

    def test_ops_struct_appends_quiesce_and_get_ops_checks_size(self):
        self.assertRegex(self.hdr, r"int \(\*quiesce_scanout\)\(struct nv_rs_kms_device \*dev\);\n\};")
        self.assertIn("int nv_rs_kms_get_ops(struct nv_rs_kms_ops *out_ops, size_t ops_size);", self.hdr)
        self.assertRegex(self.src, r"ops_size != sizeof\(\*out_ops\)")

    def test_root_free_retry_is_bounded(self):
        retry = func(self.src, "kms_retry_pending_roots")
        self.assertIn("NV_RS_KMS_ROOT_FREE_TRIES", self.src)
        self.assertIn("dev->root_free_tries++", retry)
        # the worker is re-armed only for sessions still within their budget
        self.assertRegex(retry, r"pending \|= dev->root_free_tries < NV_RS_KMS_ROOT_FREE_TRIES;")
        self.assertNotRegex(retry, r"pending = !list_empty")

    def test_hdmi_packet_failure_is_logged_on_both_send_sites(self):
        self.assertEqual(self.src.count("HDMI AVI/GCP"), 2)

class KmsCommitCacheContract(unittest.TestCase):
    def test_modeset_trigger_follows_the_programmed_bound_not_fb_width(self):
        c = func(MODESET.read_text(), "kms_hw_commit_head")
        self.assertNotIn("hw_fb_width", c)
        self.assertIn("hs->hw_max_px != kms_c67d_max_px(commit->fb_width, commit->mode.hdisplay)", c)
        self.assertIn("core_channel_class >= 0xc67dU &&", c[:c.index("cursor_changed =")])

    def test_unconfirmed_cursor_core_update_invalidates_the_cache(self):
        c = func(MODESET.read_text(), "kms_hw_commit_head")
        fast = c[c.index("} else if (cursor_changed)"):]
        fail = fast[fast.index("kms_wait_core_idle_gsp(dev)"):fast.index("hs->hw_cursor_handle_id = cur_handle_id")]
        self.assertIn("hs->hw_cursor_handle_id = ~0ULL", fail)
        self.assertIn("hs->hw_cursor_w = ~0U", fail)
        self.assertIn("return -EBUSY", fail)


if __name__ == "__main__":
    unittest.main()
