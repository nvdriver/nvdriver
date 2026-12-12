from dataclasses import replace
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from live_upgrade_resources import Client, Resource, continuity_blockers
from live_upgrade_simulation import sample_inventory


class ResourceContinuityTests(unittest.TestCase):
    def setUp(self):
        self.baseline = sample_inventory()
        self.expected = self.baseline.fingerprint()

    def blockers(self, inv, probe=True):
        return continuity_blockers(inv, self.expected, functional_probe_passed=probe)

    def test_order_independent_exact_logical_inventory(self):
        reordered = replace(self.baseline, clients=tuple(reversed(self.baseline.clients)),
                            resources=tuple(reversed(self.baseline.resources)))
        self.assertEqual(reordered.fingerprint(), self.expected)
        self.assertEqual(self.blockers(reordered), ())

    def test_missing_extra_or_changed_resources_refused(self):
        res = self.baseline.resources
        for resources in (res[:-1],
                          res + (replace(res[0], logical_id="unexpected"),),
                          res[:-1] + (replace(res[-1], state_sha256="1" * 64),),
                          res[:-1] + (replace(res[-1], kind="gpu-va"),)):
            with self.subTest(resources=resources):
                self.assertIn("logical_resource_or_client_identity_changed",
                              self.blockers(replace(self.baseline, resources=resources)))

    def test_pid_reuse_namespace_boot_and_session_changes(self):
        original = self.baseline.clients[0]
        for client in (replace(original, start_ticks=999), replace(original, namespace="other")):
            changed = replace(self.baseline, clients=(client, *self.baseline.clients[1:]),
                              resources=tuple(replace(r, owner=client) if r.owner == original else r
                                              for r in self.baseline.resources))
            self.assertIn("logical_resource_or_client_identity_changed", self.blockers(changed))
        for inv in (replace(self.baseline, boot_id="rebooted"),
                    replace(self.baseline, session_id="new-session")):
            self.assertIn("logical_resource_or_client_identity_changed", self.blockers(inv))

    def test_invalid_or_incomplete_inventory_never_verifies(self):
        res = self.baseline.resources
        clients = self.baseline.clients
        cases = (
            replace(self.baseline, complete=False),
            replace(self.baseline, complete=1),
            replace(self.baseline, resources=res + (res[0],)),
            replace(self.baseline, clients=clients + (clients[0],)),
            replace(self.baseline, clients=clients + (replace(clients[0], start_ticks=999),)),
            replace(self.baseline, clients=clients[1:]),
            replace(self.baseline, resources=(replace(res[0], kind="unknown"),)),
            replace(self.baseline, resources=(replace(res[0], state_sha256="unknown"),)),
        )
        for inv in cases:
            with self.subTest(inv=inv):
                self.assertIn("resource_inventory_invalid_or_incomplete", self.blockers(inv))

    def test_non_inventory_cannot_supply_its_own_digest(self):
        expected = self.expected
        class DigestOnly:
            def fingerprint(self):
                return expected
        self.assertIn("resource_inventory_invalid_or_incomplete", self.blockers(DigestOnly()))

    def test_matching_digests_not_sufficient_for_functional_continuity(self):
        for probe in (False, None, 1):
            with self.subTest(probe=probe):
                self.assertIn("functional_continuity_unverified", self.blockers(self.baseline, probe))
        self.assertIn("baseline_identity_missing",
                      continuity_blockers(self.baseline, None, functional_probe_passed=True))


if __name__ == "__main__":
    unittest.main()
