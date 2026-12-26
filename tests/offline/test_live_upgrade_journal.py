"""Durability and failure injection using only temporary files and offline events."""
from dataclasses import fields, replace
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

TOOLS = Path(__file__).resolve().parents[2] / "tools"
sys.path.insert(0, str(TOOLS))
from live_upgrade_transaction import Environment, Evidence, Event as E, Phase as P, Preflight
from live_upgrade_journal import Journal

ENV = Environment("linux", "test", "test", "x86_64", "manual", "test-wayland",
                  "test-service", "test-signatures", True)
CHECKS = Preflight(**{f.name: True for f in fields(Preflight)})
ALL = Evidence(**{f.name: True for f in fields(Evidence)})
CHAIN = (E.BEGIN_QUIESCE, E.QUIESCED, E.BEGIN_DETACH, E.DETACHED,
         E.BEGIN_ACTIVATE, E.ACTIVATED, E.VALIDATE, E.COMMIT)


class JournalTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.path = Path(self.tmp.name) / "transaction.db"

    def create(self, checks=CHECKS):
        return Journal(self.path, create=True, environment=ENV, preflight=checks)

    def test_delete_journal_uses_extra_sync_on_create_and_reopen(self):
        with self.create() as j:
            self.assertEqual(j.db.execute("PRAGMA journal_mode").fetchone()[0], "delete")
            self.assertEqual(j.db.execute("PRAGMA synchronous").fetchone()[0], 3)
            j.append(0, E.BEGIN_QUIESCE, ALL)
        with Journal(self.path) as j:
            self.assertEqual(j.db.execute("PRAGMA synchronous").fetchone()[0], 3)
            self.assertEqual(j.snapshot()[0], 1)

    def test_reopen_mode_is_connection_local(self):
        with self.create():
            pass
        # An unrelated connection can disable its own rollback journal.
        # The cooperating journal must not claim to observe or change it.
        other = sqlite3.connect(self.path, isolation_level=None)
        try:
            self.assertEqual(other.execute("PRAGMA journal_mode=OFF").fetchone()[0], "off")
            with Journal(self.path) as j:
                self.assertEqual(j.db.execute("PRAGMA journal_mode").fetchone()[0], "delete")
                self.assertEqual(j.db.execute("PRAGMA synchronous").fetchone()[0], 3)
                self.assertEqual(j.snapshot()[0], 0)
            self.assertEqual(other.execute("PRAGMA journal_mode").fetchone()[0], "off")
        finally:
            other.close()

    def test_creation_refuses_replaced_reserved_file(self):
        from unittest.mock import patch
        target = self.path.with_name("unrelated.db")
        with sqlite3.connect(target) as db:
            db.execute("PRAGMA journal_mode=WAL")
            db.execute("CREATE TABLE unrelated (value TEXT)")
            db.execute("INSERT INTO unrelated VALUES ('preserve')")
        db.close()
        real_connect = sqlite3.connect
        def replace_then_connect(*args, **kwargs):
            self.path.rename(self.path.with_suffix(".reserved"))
            target.rename(self.path)
            return real_connect(*args, **kwargs)
        with patch("live_upgrade_journal.sqlite3.connect", side_effect=replace_then_connect):
            with self.assertRaisesRegex(ValueError, "journal file identity changed"):
                self.create()
        with real_connect(self.path) as db:
            self.assertEqual(db.execute("PRAGMA journal_mode").fetchone()[0], "wal")
            self.assertEqual(db.execute("SELECT value FROM unrelated").fetchone()[0], "preserve")
            self.assertEqual(db.execute("SELECT name FROM sqlite_master WHERE name='header'").fetchall(), [])
        db.close()

    def test_creation_refuses_shared_writable_directory(self):
        shared = self.path.parent / "shared"
        shared.mkdir()
        shared.chmod(0o777)
        self.path = shared / "transaction.db"
        with self.assertRaisesRegex(ValueError, "trusted journal directory"):
            self.create()
        self.assertFalse(self.path.exists())

    def test_creation_refuses_untrusted_ancestor(self):
        shared = self.path.parent / "shared"
        private = shared / "private"
        private.mkdir(parents=True, mode=0o700)
        shared.chmod(0o777)
        self.path = private / "transaction.db"
        with self.assertRaisesRegex(ValueError, "trusted journal directory"):
            self.create()
        self.assertFalse(self.path.exists())

    def test_unrelated_wal_database_is_not_converted(self):
        with sqlite3.connect(self.path) as db:
            self.assertEqual(db.execute("PRAGMA journal_mode=WAL").fetchone()[0], "wal")
            db.execute("CREATE TABLE unrelated (value TEXT)")
            db.execute("INSERT INTO unrelated VALUES ('preserve')")
        db.close()
        with self.assertRaises((ValueError, sqlite3.DatabaseError)):
            Journal(self.path)
        with sqlite3.connect(self.path) as db:
            self.assertEqual(db.execute("PRAGMA journal_mode").fetchone()[0], "wal")
            self.assertEqual(db.execute("SELECT value FROM unrelated").fetchone()[0], "preserve")
        db.close()

    def test_changed_journal_mode_is_refused_without_conversion(self):
        with self.create():
            pass
        with sqlite3.connect(self.path) as db:
            self.assertEqual(db.execute("PRAGMA journal_mode=WAL").fetchone()[0], "wal")
        db.close()
        with self.assertRaisesRegex(ValueError, "unsupported journal mode"):
            Journal(self.path)
        with sqlite3.connect(self.path) as db:
            self.assertEqual(db.execute("PRAGMA journal_mode").fetchone()[0], "wal")
        db.close()

    def test_each_boundary_persisted_and_recovery_requires_observation(self):
        with self.create() as j:
            self.assertEqual(j.recovery_status()["action"], "staged_no_effect")
        for revision, event in enumerate(CHAIN):
            with Journal(self.path) as j:
                self.assertEqual(j.snapshot()[0], revision)
                j.append(revision, event, ALL)
            with Journal(self.path) as j:
                state = j.recovery_status()
                self.assertEqual(state["revision"], revision + 1)
                self.assertFalse(state["automatic_effect_replay"])
                self.assertFalse(state["live_activation_supported"])
                self.assertEqual(state["action"], "terminal" if event is E.COMMIT
                                 else "independent_observation_required")
        with Journal(self.path) as j:
            self.assertIs(j.snapshot()[1].phase, P.COMMITTED)

    def test_invalid_transition_and_stale_writer_leave_history_unchanged(self):
        with self.create() as a, Journal(self.path) as b:
            with self.assertRaises(ValueError):
                a.append(0, E.BEGIN_ACTIVATE, ALL)
            a.append(0, E.BEGIN_QUIESCE, ALL)
            with self.assertRaisesRegex(ValueError, "stale"):
                b.append(0, E.BEGIN_QUIESCE, ALL)
            with self.assertRaises(ValueError):
                b.append(1, E.QUIESCED)
            self.assertEqual(b.snapshot()[0], 1)

    def test_concurrent_writer_refused(self):
        with self.create() as a, Journal(self.path) as b:
            a.db.execute("BEGIN IMMEDIATE")
            try:
                with self.assertRaises(sqlite3.OperationalError):
                    b.append(0, E.BEGIN_QUIESCE, ALL)
            finally:
                a.db.rollback()
            self.assertEqual(b.snapshot()[0], 0)

    def test_unqualified_preflight_never_changes_state(self):
        with self.create(replace(CHECKS, session_preservation_supported=False)) as j:
            with self.assertRaisesRegex(ValueError, "session_preservation_supported"):
                j.append(0, E.BEGIN_QUIESCE, ALL)
            self.assertIs(j.snapshot()[1].phase, P.STAGED)

    def test_exclusive_creation_and_missing_resume(self):
        with self.assertRaises(sqlite3.OperationalError):
            Journal(self.path)
        self.assertFalse(self.path.exists())
        with self.create():
            with self.assertRaises(FileExistsError):
                self.create()
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)

    def test_corrupt_phase_detected(self):
        with self.create() as j:
            j.append(0, E.BEGIN_QUIESCE, ALL)
            j.db.execute("UPDATE events SET phase='COMMITTED' WHERE revision=1")
        with self.assertRaisesRegex(ValueError, "phase mismatch"):
            Journal(self.path)

    def test_failed_rollback_is_not_success(self):
        with self.create() as j:
            j.append(0, E.BEGIN_QUIESCE, ALL)
            j.append(1, E.FAIL)
            with self.assertRaises(ValueError):
                j.append(2, E.RESTORE_OLD)
            j.append(2, E.RECOVERY_FAILED)
            self.assertIs(j.snapshot()[1].phase, P.RECOVERY_REQUIRED)

    def test_crash_before_and_after_durable_commit(self):
        # Simulate process death both before and after a journal commit at
        # each effect boundary. No external operation is executed.
        for i, event in enumerate(CHAIN):
            with self.subTest(event=event.name):
                self.path = Path(self.tmp.name) / (event.name + ".db")
                with self.create() as j:
                    for seq, prior in enumerate(CHAIN[:i]):
                        j.append(seq, prior, ALL)
                for committed in (False, True):
                    script = """
import os, sys
sys.path.insert(0, sys.argv[1])
from live_upgrade_journal import Journal, encode
from live_upgrade_transaction import Event, Evidence
from dataclasses import asdict, fields
j=Journal(sys.argv[2])
revision=int(sys.argv[3]); event=Event[sys.argv[4]]
all=Evidence(**{f.name:True for f in fields(Evidence)})
if sys.argv[5]=='True':
    j.append(revision,event,all)
else:
    j.db.execute('BEGIN IMMEDIATE')
    r,state,env,preflight=j._replay()
    nxt=state.advance(event,all,environment=env,preflight=preflight)
    j.db.execute('INSERT INTO events VALUES (?,?,?,?)',(r+1,event.name,encode(asdict(all)),nxt.phase.name))
os._exit(73)
"""
                    p = subprocess.run([sys.executable, "-B", "-c", script, str(TOOLS),
                                        str(self.path), str(i), event.name, str(committed)],
                                       timeout=10)
                    self.assertEqual(p.returncode, 73)
                    with Journal(self.path) as j:
                        self.assertEqual(j.snapshot()[0], i + int(committed))
                        self.assertFalse(j.recovery_status()["automatic_effect_replay"])


if __name__ == "__main__":
    unittest.main()
