"""Check both removal phases at the C and Rust entrypoint boundary."""

import re
import unittest

if __package__:
    from .test_rmapi_workqueues import ROOT, function
else:
    from test_rmapi_workqueues import ROOT, function


class PowerSlotRemovalTests(unittest.TestCase):
    def test_unbind_releases_power_slot_under_lock_after_start_and_worker_drain(self):
        remove = function("rmapi_node.c", "nv_rs_rmapi_node_gpu_remove_dev")
        release = "nv_rs_rmapi_gpu_release_power_slot(remove_gpu_id);"
        self.assertEqual(remove.count(release), 1)
        drain = remove.index("wait_event(nv_rs_rmapi_owner_wq, nv_rs_rmapi_node_start_idle(minor));")
        join = remove.index("nv_rs_gpu_owner_runtime_stop(owner);")
        reacquire = remove.rindex("nv_rs_rmapi_lock_acquire();", 0, remove.index(release))
        unlock = remove.index("mutex_unlock(&nv_rs_rmapi_lock);", reacquire)
        self.assertLess(drain, join)
        self.assertLess(join, reacquire)
        self.assertLess(remove.index(release), unlock)
        self.assertLess(remove.index(release), remove.index("if (stop_err == 0)"))

    def test_failed_add_paths_undo_facts_and_release_power_slot_under_lock(self):
        rollback = function("rmapi_node.c", "nv_rs_rmapi_gpu_rollback_add_locked")
        calls = (
            "lockdep_assert_held(&nv_rs_rmapi_lock);",
            "nv_rs_rmapi_gpu_remove(",
            "nv_rs_rmapi_gpu_release_power_slot(gpu_id);",
        )
        positions = [rollback.index(call) for call in calls]
        self.assertEqual(positions, sorted(positions))

        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        add = re.search(r"^int nv_rs_rmapi_node_gpu_add_desc\(.*?^\}", source, re.M | re.S)
        self.assertIsNotNone(add)
        for failure in ("if (minor >= NV_RS_RMAPI_MAX_GPUS", "if (result)"):
            path = add.group().split(failure, 1)[1].split("\n    }", 1)[0]
            self.assertIn("nv_rs_rmapi_gpu_rollback_add_locked(&gpu, gpu_id);", path)
