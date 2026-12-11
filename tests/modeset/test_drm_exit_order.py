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

    def test_gpu_remove_leaks_instead_of_dropping_or_deferring_active_fbs(self):
        m = re.search(r"\nstatic void nv_rs_drm_cb_gpu_remove\(.*?\n\}", self.src, re.S)
        self.assertIsNotNone(m)
        body = m.group(0)
        # PCI access is retired after this callback: no deferred HW retry, leak on failure.
        self.assertIn("bool done = nv_rs_drm_quiesce_crtcs(found)", body)
        self.assertNotIn("quiesce_or_defer", body)
        self.assertRegex(body, r"if \(done\) \{\s*drm_dev_put\(dev\);")
        self.assertIn("leaking drm device", body)

    def test_exit_drains_deferred_teardowns(self):
        body = function_body(self.src, "nv_rs_drm_exit") or ""
        self.assertIn("cancel_delayed_work_sync(&nv_rs_drm_teardown_work)", body)
        self.assertIn("nv_rs_drm_teardown_run(true)", body)


if __name__ == "__main__":
    unittest.main()
