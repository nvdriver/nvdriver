import importlib.util
import pathlib
import sys
import unittest
from dataclasses import fields, replace

path = pathlib.Path(__file__).resolve().parents[2] / "tools/live_upgrade_transaction.py"
spec = importlib.util.spec_from_file_location("live_upgrade_transaction", path)
m = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = m
spec.loader.exec_module(m)

E, P, T = m.Event, m.Phase, m.Transaction
ALL = m.Evidence(**{f.name: True for f in fields(m.Evidence)})
CHECKS = m.Preflight(**{f.name: True for f in fields(m.Preflight)})
ENV = m.Environment("linux", "6.12-test", "6.12-test", "x86_64", "pacman",
                    "kwin-wayland", "systemd", "secure-boot", True)
CHAIN = (E.BEGIN_QUIESCE, E.QUIESCED, E.BEGIN_DETACH, E.DETACHED,
         E.BEGIN_ACTIVATE, E.ACTIVATED, E.VALIDATE, E.COMMIT)


def through(n):
    t = T()
    for event in CHAIN[:n]:
        t = t.advance(event, ALL, environment=ENV, preflight=CHECKS)
    return t


class ProtocolTests(unittest.TestCase):
    def test_complete_ordered_path(self):
        self.assertIs(through(len(CHAIN)).phase, P.COMMITTED)

    def test_backend_independent_simulated_profiles(self):
        # Synthetic qualified adapters only; not platform certification.
        for package, session, service, security in (
            ("pacman", "kwin-wayland", "systemd", "secure-boot"),
            ("apt", "gnome-wayland", "systemd", "mok"),
            ("dnf", "gnome-wayland", "systemd", "mok"),
            ("zypper", "x11", "systemd", "mok"),
            ("nix", "wlroots", "systemd", "signed"),
            ("rpm-ostree", "kwin-wayland", "systemd", "signed"),
            ("xbps", "x11", "runit", "verified-disabled"),
            ("manual", "headless", "openrc", "verified-disabled"),
        ):
            env = replace(ENV, package_backend=package, session_backend=session,
                          service_backend=service, security_backend=security)
            with self.subTest(package=package):
                self.assertEqual(m.missing_preflight(env, CHECKS), ())
                self.assertIs(T().advance(E.BEGIN_QUIESCE, environment=env,
                                          preflight=CHECKS).phase, P.QUIESCING)

    def test_unqualified_and_unknown_environment(self):
        for env in (replace(ENV, adapter_qualified=False),
                    replace(ENV, os_family="freebsd"),
                    replace(ENV, target_kernel="other"),
                    replace(ENV, running_kernel="", target_kernel=""),
                    replace(ENV, architecture="unknown"),
                    replace(ENV, package_backend="unknown"),
                    replace(ENV, service_backend="unknown"),
                    replace(ENV, session_backend="unknown"),
                    replace(ENV, security_backend="unknown")):
            with self.subTest(env=env), self.assertRaises(ValueError):
                T().advance(E.BEGIN_QUIESCE, environment=env, preflight=CHECKS)

    def test_each_preflight_check_is_required(self):
        for f in fields(m.Preflight):
            for value in (False, None, 1):
                checks = replace(CHECKS, **{f.name: value})
                with self.subTest(field=f.name, value=value), self.assertRaises(ValueError):
                    T().advance(E.BEGIN_QUIESCE, environment=ENV, preflight=checks)

    def test_no_out_of_order_transitions(self):
        for i, expected in enumerate(CHAIN):
            for event in CHAIN:
                if event is not expected:
                    with self.subTest(i=i, event=event), self.assertRaises(ValueError):
                        through(i).advance(event, ALL, environment=ENV, preflight=CHECKS)

    def test_individual_transition_evidence(self):
        for i, names in (
            (1, ("clients_quiesced",)),
            (2, ("clients_quiesced", "old_references_released")),
            (3, ("old_driver_detached",)),
            (5, ("new_identity_verified",)),
            (6, ("new_identity_verified", "clients_and_display_restored")),
            (7, ("new_identity_verified", "clients_and_display_restored")),
        ):
            for name in names:
                with self.subTest(i=i, field=name), self.assertRaises(ValueError):
                    through(i).advance(CHAIN[i], replace(ALL, **{name: False}))

    def test_failure_and_interrupted_intents(self):
        self.assertIs(T().advance(E.FAIL).phase, P.ABORTED)
        for i in range(1, len(CHAIN)):
            r = through(i).advance(E.FAIL)
            self.assertIs(r.phase, P.ROLLBACK_REQUIRED)
            with self.assertRaises(ValueError):
                r.advance(E.RESTORE_OLD)
            self.assertIs(r.advance(E.RESTORE_OLD, ALL).phase, P.ROLLED_BACK)

    def test_rollback_failure_never_success(self):
        r = through(3).advance(E.FAIL)
        with self.assertRaises(ValueError):
            r.advance(E.FAIL)
        r = r.advance(E.RECOVERY_FAILED)
        self.assertIs(r.phase, P.RECOVERY_REQUIRED)
        with self.assertRaises(ValueError):
            r.advance(E.RESTORE_OLD, ALL)

    def test_terminal_states(self):
        for phase in (P.COMMITTED, P.ROLLED_BACK, P.ABORTED, P.RECOVERY_REQUIRED):
            for event in E:
                with self.subTest(phase=phase, event=event), self.assertRaises(ValueError):
                    T(phase).advance(event, ALL)

    def test_missing_preflight(self):
        with self.assertRaises(ValueError):
            T().advance(E.BEGIN_QUIESCE)


if __name__ == "__main__":
    unittest.main()
