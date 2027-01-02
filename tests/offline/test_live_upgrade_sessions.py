"""Synthetic login-session evidence; no host session query or GPU access."""
from dataclasses import replace
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from live_upgrade_resources import CandidateObservation, Client
from live_upgrade_sessions import Session, observe_membership, reconcile_membership

BOOT = "12345678-1234-1234-1234-123456789abc"
NS = "pid:[4026531836]"


class SessionTests(unittest.TestCase):
    def setUp(self):
        self.a = Client(NS, 22, 101)
        self.b = Client(NS, 33, 202)
        self.observed = CandidateObservation(BOOT, (self.a, self.b), 2, False)
        self.desktop = Session("s1", "seat0", "wayland", True, False, "s1")
        self.background = Session("s2", "seat1", "x11", False, False, "s3")
        self.identity = Mock(side_effect=lambda pid: {22:self.a,33:self.b}[pid])
        self.reader = Mock(side_effect=lambda pid: {22:self.desktop,33:self.background}[pid])

    def observe(self, observation=None, **kwargs):
        return observe_membership(observation or self.observed, namespace=NS,
                                  identity=self.identity, lookup=self.reader,
                                  boot=lambda: BOOT, **kwargs)

    def test_two_sessions_and_wrong_seat_claim(self):
        report, evidence = self.observe()
        self.assertEqual(report["stable_session_memberships"], 2)
        self.assertEqual(report["active_local_graphical_memberships"], 1)
        self.assertNotIn("seat0", str(report))
        wrong = ((self.a, replace(self.desktop, seat="seat9")), (self.b,self.background))
        result = reconcile_membership(evidence, wrong)
        self.assertIn("observed_session_membership_missing", result["blockers"])
        right = reconcile_membership(evidence, ((self.a,self.desktop),(self.b,self.background)))
        self.assertTrue(right["observed_memberships_matched"])
        self.assertFalse(right["display_ownership_verified"])
        self.assertFalse(right["live_activation_supported"])

    def test_unmapped_namespace_does_not_query_pid(self):
        other = Client("pid:[4026539999]",22,101)
        report, evidence = self.observe(CandidateObservation(BOOT,(other,),1,False))
        self.reader.assert_not_called()
        self.identity.assert_not_called()
        self.assertEqual(report["unresolved_session_memberships"],1)
        self.assertFalse(reconcile_membership(evidence, ())["observed_memberships_matched"])

    def test_session_or_pid_changes_discard_membership(self):
        self.reader.side_effect = [self.desktop, replace(self.desktop, active=False, seat_active="s2")]
        obs = CandidateObservation(BOOT,(self.a,),1,False)
        report, evidence = self.observe(obs)
        self.assertEqual(report["stable_session_memberships"],0)
        self.assertEqual(evidence.memberships,())
        self.reader.side_effect = [self.desktop,self.desktop]
        self.identity.side_effect = [self.a,replace(self.a,start_ticks=102)]
        report, evidence = self.observe(obs)
        self.assertEqual(report["stable_session_memberships"],0)

    def test_unknown_remote_and_inconsistent_active_seat(self):
        obs = CandidateObservation(BOOT,(self.a,),1,False)
        for invalid in (None, replace(self.desktop,remote=True),
                        replace(self.desktop,seat_active="s2"), replace(self.desktop,kind="tty")):
            with self.subTest(invalid=invalid):
                self.reader.side_effect = [invalid,invalid]
                report,evidence = self.observe(obs)
                self.assertEqual(report["stable_session_memberships"],0)
                self.assertFalse(evidence.memberships)

    def test_conflicting_seat_observations_discard_both(self):
        self.reader.side_effect = lambda pid: self.desktop if pid == 22 else Session("s2","seat0","x11",True,False,"s2")
        report, evidence = self.observe()
        self.assertEqual(report["stable_session_memberships"],0)
        self.assertEqual(report["unresolved_session_memberships"],2)
        self.assertFalse(reconcile_membership(evidence, ())["observed_memberships_matched"])

    def test_conflicting_session_metadata_discarded(self):
        self.reader.side_effect = lambda pid: self.desktop if pid == 22 else replace(self.desktop,kind="x11")
        report,evidence=self.observe()
        self.assertEqual(report["stable_session_memberships"],0)
        self.assertEqual(evidence.memberships,())

    def test_boot_change_discards_membership(self):
        report,evidence = observe_membership(self.observed,namespace=NS,identity=self.identity,
                                             lookup=self.reader,boot=Mock(side_effect=[BOOT,"other"]))
        self.assertEqual(report["stable_session_memberships"],0)
        self.assertEqual(evidence.memberships,())

    def test_sd_login_reader_rejects_unavailable_or_conflicting_data(self):
        from live_upgrade_sessions import LocalSdLogin
        adapter = object.__new__(LocalSdLogin)
        adapter.sd_pid_get_session = Mock()
        adapter.sd_session_get_seat = Mock()
        adapter.sd_session_get_type = Mock()
        adapter.sd_session_is_active = Mock(return_value=1)
        adapter.sd_session_is_remote = Mock(return_value=0)
        adapter.sd_seat_get_active = Mock()
        adapter.string = Mock(side_effect=["s1","seat0","wayland","s1"])
        self.assertEqual(adapter.lookup(22),self.desktop)
        adapter.string.assert_any_call(adapter.sd_pid_get_session,22)
        adapter.string.assert_any_call(adapter.sd_seat_get_active,b"seat0",None)
        adapter.string.side_effect = [None]
        self.assertIsNone(adapter.lookup(22))
        adapter.string.side_effect = ["s1","seat0","wayland","s2"]
        with self.assertRaises(ValueError):
            adapter.lookup(22)
        adapter.string.reset_mock()
        self.assertIsNone(adapter.lookup(0))
        adapter.string.assert_not_called()

    def test_unavailable_library_does_not_guess_membership(self):
        import os
        from live_upgrade_sessions import observe_local_sessions
        me = Client(NS,os.getpid(),101)
        identity = Mock(return_value=me)
        with patch("live_upgrade_sessions.Path.readlink",return_value=Path(NS)), patch("live_upgrade_sessions.LocalSdLogin",side_effect=OSError("not available")):
            report, evidence = observe_local_sessions(self.observed,identity=identity,boot=lambda:BOOT)
        self.assertFalse(report["local_sd_login_available"])
        self.assertEqual(report["unresolved_session_memberships"],2)
        identity.assert_called_once_with(os.getpid())
        self.assertEqual(evidence.memberships,())

if __name__ == "__main__":
    unittest.main()
