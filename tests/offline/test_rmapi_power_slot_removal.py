"""Check both removal phases at the C and Rust entrypoint boundary."""

import re
import unittest

if __package__:
    from .test_rmapi_workqueues import ROOT, function
else:
    from test_rmapi_workqueues import ROOT, function


class PowerSlotRemovalTests(unittest.TestCase):
    def test_platform_removal_releases_under_lock_after_draining_starts(self):
        remove = function("rmapi_node.c", "nv_rs_rmapi_node_gpu_remove_dev")
        release = "nv_rs_rmapi_gpu_release_power_slot(remove_gpu_id);"
        self.assertIn("if (!pdev)\n        " + release, remove)
        self.assertEqual(remove.count(release), 1)
        drain = remove.index("nv_rs_rmapi_drain_starts(minor);")
        join = remove.index("nv_rs_gpu_owner_runtime_stop(owner);")
        reacquire = remove.rindex("nv_rs_rmapi_lock_acquire();", 0, remove.index(release))
        unlock = remove.index("mutex_unlock(&nv_rs_rmapi_lock);", reacquire)
        self.assertLess(drain, join)
        self.assertLess(join, reacquire)
        self.assertLess(remove.index(release), unlock)
        self.assertLess(remove.index(release), remove.index("if (stop_err == 0)"))

    def test_pci_removal_releases_once_after_the_final_join(self):
        remove = function("pci_driver.c", "nv_rs_remove")
        release = "nv_rs_rmapi_node_release_power_slot(gpu_id);"
        self.assertEqual(remove.count(release), 1)
        self.assertLess(remove.index("nv_rs_rmapi_node_gpu_remove(pdev);"), remove.index(release))
        self.assertLess(remove.index("nv_rs_gpu_owner_runtime_stop(owner);"), remove.index(release))
        self.assertLess(remove.index(release), remove.index("if (stop_err)"))
        release_slot = function("rmapi_node.c", "nv_rs_rmapi_node_release_power_slot")
        parts = ("nv_rs_rmapi_lock_acquire();", "nv_rs_rmapi_gpu_release_power_slot(gpu_id);",
                 "mutex_unlock(&nv_rs_rmapi_lock);")
        self.assertEqual(release_slot.count(parts[1]), 1)
        self.assertEqual([release_slot.index(part) for part in parts],
                         sorted(release_slot.index(part) for part in parts))

    def test_failed_add_only_releases_without_a_pci_owner(self):
        rollback = function("rmapi_node.c", "nv_rs_rmapi_gpu_rollback_add_locked")
        calls = (
            "lockdep_assert_held(&nv_rs_rmapi_lock);",
            "nv_rs_rmapi_gpu_remove(",
            "if (!has_owner)\n        nv_rs_rmapi_gpu_release_power_slot(gpu_id);",
        )
        for call in calls:
            self.assertIn(call, rollback)
        positions = [rollback.index(call) for call in calls]
        self.assertEqual(positions, sorted(positions))

        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        add = re.search(r"^int nv_rs_rmapi_node_gpu_add_desc\(.*?^\}", source, re.M | re.S)
        self.assertIsNotNone(add)
        body = add.group()
        call = "nv_rs_rmapi_gpu_rollback_add_locked(&gpu, gpu_id, desc->owner);"
        self.assertEqual(body.count(call), 2)
        self.assertLess(body.index(call), body.index("node->live = true;"))
        _, late_failure = body.split("result = misc_register(&node->misc);\n    if (result) {", 1)
        late_failure = late_failure.split("\n    }", 1)[0]
        parts = ("node->live = false;", call, "mutex_unlock(&nv_rs_rmapi_lock);",
                 "nv_rs_rmapi_drain_starts(minor);", "return result;")
        for part in parts:
            self.assertIn(part, late_failure)
        self.assertEqual([late_failure.index(part) for part in parts],
                         sorted(late_failure.index(part) for part in parts))
        self.assertNotIn("nv_rs_rmapi_gpu_release_power_slot", late_failure)
        drain = function("rmapi_node.c", "nv_rs_rmapi_drain_starts")
        self.assertIn("wait_event(nv_rs_rmapi_owner_wq,", drain)
        self.assertIn("atomic_read(&nv_rs_rmapi_gpu_nodes[minor].runtime_start_users) == 0", drain)

    def test_live_state_releases_with_power_slot_not_inforom_remove(self):
        inforom = (ROOT / "src/nvidia/kernel/rmapi_inforom.rs").read_text()
        inforom_rm = re.search(
            r'pub unsafe extern "C" fn nv_rs_rmapi_gpu_inforom_remove\(.*?^\}',
            inforom,
            re.M | re.S,
        )
        self.assertIsNotNone(inforom_rm)
        self.assertNotIn("release_live_state", inforom_rm.group())

        node_rs = (ROOT / "src/nvidia/kernel/rmapi_node.rs").read_text()
        release_fn = re.search(
            r'pub extern "C" fn nv_rs_rmapi_gpu_release_power_slot\(.*?^\}',
            node_rs,
            re.M | re.S,
        )
        self.assertIsNotNone(release_fn)
        body = release_fn.group()
        call = "release_live_state(gpu_id);"
        self.assertEqual(body.count(call), 1)
        self.assertLess(body.index(call), body.index("power_limit_slot(gpu_id, false)"))
        self.assertEqual(node_rs.count("release_live_state("), 2)
