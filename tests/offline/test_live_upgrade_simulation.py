from pathlib import Path
from dataclasses import replace
from unittest.mock import patch
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from live_upgrade_artifacts import create_manifest
from live_upgrade_journal import Journal
from live_upgrade_simulation import (CHAIN, EFFECTS, Fixture, SimulatedInterruption,
                                     create_simulation, reconcile_simulation, run_simulation)
from live_upgrade_transaction import Environment, Phase as P, Preflight


class SimulationTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.old = self.root / "old"
        self.new = self.root / "new"
        for folder, content in ((self.old, b"old"), (self.new, b"new")):
            folder.mkdir()
            (folder / "driver.ko").write_bytes(content)
        self.args = (self.old, create_manifest(self.old, "test", {"driver.ko": "module"}),
                     self.new, create_manifest(self.new, "test", {"driver.ko": "module"}),
                     "test")
        self.path = self.root / "tx.db"

    def test_complete_bound_transaction(self):
        fixture = Fixture()
        with create_simulation(self.path, *self.args, fixture=fixture) as j:
            result = run_simulation(j, fixture, *self.args)
            self.assertEqual(result["phase"], "COMMITTED")
            self.assertFalse(result["live_activation_supported"])
        with Journal(self.path) as j:
            self.assertEqual(j.snapshot()[0], 8)
            self.assertNotEqual(j.generation_binding()["old_sha256"],
                                j.generation_binding()["new_sha256"])

    def test_wrong_or_changed_artifacts_fail_before_transition(self):
        fixture = Fixture()
        with create_simulation(self.path, *self.args, fixture=fixture) as j:
            wrong = (self.args[2], self.args[3], self.args[0], self.args[1], "test")
            with self.assertRaisesRegex(ValueError, "binding mismatch"):
                run_simulation(j, fixture, *wrong)
            (self.new / "driver.ko").write_bytes(b"mutated")
            with self.assertRaises(ValueError):
                run_simulation(j, fixture, *self.args)
            self.assertIs(j.snapshot()[1].phase, P.STAGED)

    def test_every_recorded_boundary_requires_observation_not_replay(self):
        for i, event in enumerate(CHAIN):
            for point in ("after_journal", "after_effect"):
                if point == "after_effect" and event not in EFFECTS:
                    continue
                with self.subTest(event=event.name, point=point):
                    path = self.root / f"{event.name}-{point}.db"
                    fixture = Fixture()
                    with create_simulation(path, *self.args, fixture=fixture) as j:
                        with self.assertRaises(SimulatedInterruption):
                            run_simulation(j, fixture, *self.args, interrupt=(event, point))
                    with Journal(path) as j:
                        self.assertEqual(j.snapshot()[0], i + 1)
                        before = vars(fixture).copy()
                        with self.assertRaisesRegex(ValueError, "nonfresh"):
                            run_simulation(j, fixture, *self.args)
                        result = reconcile_simulation(j, fixture)
                        self.assertEqual(vars(fixture), before)
                        if event is CHAIN[-1]:
                            self.assertEqual(result["phase"], "COMMITTED")
                        elif fixture.evidence().old_identity_and_session_restored:
                            self.assertEqual(result["phase"], "ROLLED_BACK")
                        else:
                            self.assertEqual(result["phase"], "ROLLBACK_REQUIRED")
                            # Supply a separate synthetic observation of old
                            # restoration, never invoke an automatic action.
                            self.assertEqual(reconcile_simulation(j, Fixture(simulation_id=fixture.simulation_id, transaction_id=fixture.transaction_id))["phase"], "ROLLED_BACK")

    def test_unrelated_fixture_cannot_close_transaction(self):
        fixture = Fixture()
        with create_simulation(self.path, *self.args, fixture=fixture) as j:
            with self.assertRaises(SimulatedInterruption):
                run_simulation(j, fixture, *self.args, interrupt=(CHAIN[0], "after_effect"))
        with Journal(self.path) as j:
            before = j.snapshot()
            with self.assertRaisesRegex(ValueError, "instance"):
                reconcile_simulation(j, Fixture())
            self.assertEqual(j.snapshot(), before)
            self.assertEqual(reconcile_simulation(j, fixture)["phase"], "ROLLBACK_REQUIRED")
            observed = replace(fixture, generation="old", clients_quiesced=False,
                               references_released=False, session_restored=True)
            self.assertEqual(reconcile_simulation(j, observed)["phase"], "ROLLED_BACK")

    def test_fixture_exclusively_claimed_across_journals(self):
        from concurrent.futures import ThreadPoolExecutor
        fixture = Fixture()
        def attempt(i):
            path = self.root / f'claim-{i}.db'
            try:
                with create_simulation(path, *self.args, fixture=fixture) as j:
                    return path, j.generation_binding()
            except ValueError:
                return None
        with ThreadPoolExecutor(max_workers=2) as pool:
            claims = [x for x in pool.map(attempt, range(2)) if x is not None]
        self.assertEqual(len(claims), 1)
        path, binding = claims[0]
        self.assertEqual(binding['transaction_id'], fixture.transaction_id)
        with Journal(path) as j:
            self.assertEqual(run_simulation(j, fixture, *self.args)['phase'], 'COMMITTED')
        with self.assertRaisesRegex(ValueError, 'claimed'):
            create_simulation(self.root/'later.db', *self.args, fixture=fixture)

    def test_v4_readable_but_not_exclusively_bound(self):
        from live_upgrade_simulation import generation_binding
        fixture=Fixture()
        env=Environment('linux','test','test','simulation','simulation','simulation','simulation','simulation')
        binding=generation_binding(*self.args)
        binding.update(session_sha256=fixture.inventory.fingerprint(),simulation_id=fixture.simulation_id)
        with Journal(self.path,create=True,environment=env,preflight=Preflight(),binding=binding) as j:
            self.assertEqual(j.generation_binding(),binding)
            with self.assertRaisesRegex(ValueError,'transaction'):
                reconcile_simulation(j,fixture)
            self.assertEqual(j.snapshot()[0],0)

    def test_digest_only_observation_cannot_verify_any_session(self):
        fixture = Fixture()
        expected = fixture.inventory.fingerprint()
        class DigestOnly:
            def fingerprint(self):
                return expected
        fixture.inventory = DigestOnly()
        self.assertFalse(fixture.evidence(expected).old_identity_and_session_restored)
        fixture.clients_quiesced = fixture.references_released = True
        self.assertFalse(fixture.evidence(expected).clients_quiesced)
        self.assertFalse(fixture.evidence(expected).old_references_released)
        with self.assertRaisesRegex(ValueError, "intact simulation fixture"):
            create_simulation(self.path, *self.args, fixture=Fixture(inventory=DigestOnly()))

    def test_resource_loss_cannot_commit_or_claim_rollback(self):
        fixture = Fixture()
        original = Fixture.effect
        def lose_buffer(self, event):
            original(self, event)
            if event.name == "ACTIVATED":
                self.inventory = replace(self.inventory, resources=self.inventory.resources[:-1])
        with create_simulation(self.path, *self.args, fixture=fixture) as j:
            with patch.object(Fixture, "effect", lose_buffer):
                with self.assertRaisesRegex(ValueError, "missing evidence"):
                    run_simulation(j, fixture, *self.args)
            self.assertIs(j.snapshot()[1].phase, P.ACTIVE)
            self.assertIn("session_sha256", j.generation_binding())
        with Journal(self.path) as j:
            damaged = Fixture(inventory=fixture.inventory, simulation_id=fixture.simulation_id, transaction_id=fixture.transaction_id)
            self.assertEqual(reconcile_simulation(j, damaged)["phase"], "ROLLBACK_REQUIRED")
            self.assertEqual(reconcile_simulation(j, Fixture(simulation_id=fixture.simulation_id, transaction_id=fixture.transaction_id))["phase"], "ROLLED_BACK")

    def test_unverified_rendering_cannot_commit(self):
        fixture = Fixture()
        original = Fixture.effect
        def failed_probe(self, event):
            original(self, event)
            if event.name == "ACTIVATED":
                self.functional_probe_passed = False
        with create_simulation(self.path, *self.args, fixture=fixture) as j:
            with patch.object(Fixture, "effect", failed_probe):
                with self.assertRaisesRegex(ValueError, "missing evidence"):
                    run_simulation(j, fixture, *self.args)
            self.assertIs(j.snapshot()[1].phase, P.ACTIVE)
            self.assertEqual(reconcile_simulation(j, Fixture(functional_probe_passed=False, simulation_id=fixture.simulation_id, transaction_id=fixture.transaction_id))["phase"],
                             "ROLLBACK_REQUIRED")

    def test_pid_reuse_at_start_rejected_without_transition(self):
        fixture = Fixture()
        inv = fixture.inventory
        original = inv.clients[0]
        changed = replace(original, start_ticks=original.start_ticks + 1)
        with create_simulation(self.path, *self.args, fixture=fixture) as j:
            fixture.inventory = replace(inv, clients=(changed, *inv.clients[1:]),
                                        resources=tuple(replace(r, owner=changed) if r.owner == original else r
                                                        for r in inv.resources))
            with self.assertRaisesRegex(ValueError, "intact bound"):
                run_simulation(j, fixture, *self.args)
            self.assertIs(j.snapshot()[1].phase, P.STAGED)

    def test_v2_binding_readable_but_not_accepted_for_continuity(self):
        fixture = Fixture()
        from live_upgrade_simulation import generation_binding
        env = Environment("linux", "test", "test", "simulation", "simulation",
                          "simulation", "simulation", "simulation")
        with Journal(self.path, create=True, environment=env, preflight=Preflight(),
                     binding=generation_binding(*self.args)) as j:
            self.assertNotIn("session_sha256", j.generation_binding())
            with self.assertRaisesRegex(ValueError, "session-bound"):
                run_simulation(j, fixture, *self.args)
            with self.assertRaisesRegex(ValueError, "bound simulation"):
                reconcile_simulation(j, Fixture())
        with Journal(self.path) as j:
            self.assertEqual(j.snapshot()[0], 0)

    def test_v3_binding_readable_but_not_instance_bound(self):
        from live_upgrade_simulation import generation_binding
        fixture = Fixture()
        env = Environment("linux", "test", "test", "simulation", "simulation", "simulation", "simulation", "simulation")
        binding = generation_binding(*self.args)
        binding["session_sha256"] = fixture.inventory.fingerprint()
        with Journal(self.path, create=True, environment=env, preflight=Preflight(), binding=binding) as j:
            self.assertEqual(j.generation_binding(), binding)
            with self.assertRaisesRegex(ValueError, "instance"):
                reconcile_simulation(j, fixture)
            self.assertEqual(j.snapshot()[0], 0)
        with Journal(self.path) as j:
            self.assertEqual(j.generation_binding(), binding)

    def test_nonfixture_rejected_and_legacy_journal_not_bound(self):
        fixture = Fixture()
        with create_simulation(self.path, *self.args, fixture=fixture) as j:
            with self.assertRaises(TypeError):
                run_simulation(j, object(), *self.args)
            self.assertIs(j.snapshot()[1].phase, P.STAGED)
        env = Environment("linux", "test", "test", "simulation", "simulation",
                          "simulation", "simulation", "simulation")
        with Journal(self.root / "legacy.db", create=True, environment=env,
                     preflight=Preflight()) as legacy:
            self.assertIsNone(legacy.generation_binding())
            with self.assertRaisesRegex(ValueError, "binding mismatch"):
                run_simulation(legacy, Fixture(), *self.args)
            with self.assertRaisesRegex(ValueError, "bound simulation"):
                reconcile_simulation(legacy, Fixture())


if __name__ == "__main__":
    unittest.main()
