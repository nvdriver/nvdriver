"""Order of the GM107 boost attachment inside the legacy bring-up.

The kernel glue cannot be linked in a host test, so this checks the source of
`boot_maxwell_pascal_pre_gsp_inner` (src/nvidia/kernel/adapter_start.rs):

- the read-only check owed after an unconfirmed boost session
  (`gm107_boost_precheck`) runs on the GM107 right after the register lock is
  taken, before every engine stage and before the runtime is activated; a
  failure or a blocked admission returns from the bring-up there;
- the session's own boost (`gm107_boost_start`) stays after the runtime
  activation, holds no earlier state, and reserves its module-lifetime record
  (GM107 only) before the library call that can write;
- no later session restores: the check step never calls a restore or a boost,
  and only a passed check retires the record.

The decisions themselves are unit-tested in nv_rs_core (gm107_p0_attach) and in
the kernel unit tests (`pm_tests::gm107_ledger`, src/nvidia/kernel/gpu.rs).
"""
import re
import unittest
from pathlib import Path

SOURCE = Path(__file__).resolve().parents[2] / "src/nvidia/kernel/adapter_start.rs"


def function_body(text, name):
    start = text.index(f"fn {name}(")
    following = re.search(r"\n(?:#\[[^\n]*\]\n|///[^\n]*\n)*(?:pub(?:\([a-z]+\))? )?(?:unsafe )?fn ", text[start + 1:])
    return text[start:start + 1 + following.start()] if following else text[start:]


class Gm107BoostResolveOrderTests(unittest.TestCase):
    def setUp(self):
        self.text = SOURCE.read_text()
        self.bringup = function_body(self.text, "boot_maxwell_pascal_pre_gsp_inner")

    def test_kept_state_is_resolved_before_any_engine_stage(self):
        body = self.bringup
        lock = body.index("let mut guard = unsafe { lease.lock_register_io() }?;")
        resolve = body.index("gm107_boost_precheck(lease, &mut guard)?;")
        self.assertEqual(body.count("gm107_boost_precheck("), 1)
        self.assertLess(lock, resolve)
        # Nothing but comments, the cfg attribute and the GM107 gate between the lock and the
        # resolution.
        between = body[body.index(";", lock) + 1:resolve]
        code = [line.strip() for line in between.splitlines()
                if line.strip() and not line.strip().startswith(("//", "#[cfg"))]
        self.assertEqual(code, ["if profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gm107 {"])
        for stage in ("acr_bootstrap_plan(", "pmu_pri_reset_mmio(", "exec_legacy_mmio_ops(",
                      "activate_legacy_runtime("):
            self.assertIn(stage, body)
            self.assertLess(resolve, body.index(stage), stage)

    def test_fresh_boost_stays_after_runtime_activation(self):
        body = self.bringup
        activate = body.index("activate_legacy_runtime(")
        start = body.index("gm107_boost_start(lease, profile)")
        park = body.index("nv_rs_runtime_park_wait(pci)")
        stop = body.index("gm107_boost_stop(lease, &mut gm107_boost)")
        deactivate = body.index("deactivate_runtime(pci)")
        self.assertEqual(body.count("gm107_boost_start("), 1)
        self.assertTrue(activate < start < park < stop < deactivate)

    def test_record_is_reserved_before_the_first_boost_write(self):
        start = function_body(self.text, "gm107_boost_start")
        reserve = start.index("if profile.id == ChipId::Gm107 && !lease.reserve_gm107_recovery_slot() {")
        self.assertEqual(start.count("reserve_gm107_recovery_slot("), 1)
        self.assertEqual(self.text.count("reserve_gm107_recovery_slot("), 1)
        self.assertLess(start.index("lease.lock_register_io()"), reserve)
        self.assertLess(reserve, start.index("attachment.start("))
        refused = start[reserve:start.index("}", reserve)]
        self.assertIn("return attachment;", refused)

    def test_no_step_writes_an_earlier_session_state(self):
        start = function_body(self.text, "gm107_boost_start").split("{", 1)[1]
        for forbidden in ("gm107_recovery_admission", "verify_unconfirmed", ".stop("):
            self.assertNotIn(forbidden, start, forbidden)
        self.assertIn("Attachment::new(enabled)", start)
        check = function_body(self.text, "gm107_boost_precheck").split("{", 1)[1]
        self.assertIn("verify_unconfirmed(", check)
        self.assertEqual(self.text.count("lease.gm107_recovery_admission()"), 1)
        admission = check.index("lease.gm107_recovery_admission()")
        for forbidden in ("nv_rs_gm107_p0_boost()", ".start(", ".stop(", "restore", "Attachment"):
            self.assertNotIn(forbidden, check, forbidden)
        # A blocked admission refuses before the check and leaves the record as it is.
        blocked = check.index("Gm107RecoveryAdmission::Blocked")
        blocked_arm = check[blocked:check.index("}", blocked)]
        self.assertIn("return Err(-5);", blocked_arm)
        self.assertNotIn("finish_gm107_recovery", blocked_arm)
        verify = check.index("verify_unconfirmed(")
        self.assertTrue(admission < blocked < verify)
        # Only a passed check retires the record; a failed one keeps it pending.
        failure = check.index("if state.is_failure()")
        kept = check.index("lease.finish_gm107_recovery(true);")
        retired = check.index("lease.finish_gm107_recovery(false);")
        self.assertTrue(verify < failure < kept < retired)
        self.assertLess(check.index("return Err(-5);", kept), retired)
        self.assertEqual(check.count("lease.finish_gm107_recovery(false);"), 1)
        stop = function_body(self.text, "gm107_boost_stop")
        self.assertLess(stop.index("attachment.ends_unconfirmed()"),
                        stop.index("lease.finish_gm107_recovery(true);"))


if __name__ == "__main__":
    unittest.main()
