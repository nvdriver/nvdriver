"""Durable, offline upgrade protocol journal. No live driver operations.

Only the reference state machine is persisted. A real adapter must independently
observe hardware and session state; this journal grants no activation authority.
"""
from dataclasses import asdict
import json
import os
import re
from pathlib import Path
import sqlite3
import stat
from live_upgrade_transaction import Environment, Evidence, Event, Phase, Preflight, Transaction

TERMINAL = frozenset((Phase.ABORTED, Phase.COMMITTED, Phase.ROLLED_BACK,
                      Phase.RECOVERY_REQUIRED))


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False)


def evidence_values(kind, value):
    if not isinstance(value, dict) or set(value) != set(kind.__dataclass_fields__):
        raise ValueError("invalid evidence fields")
    if any(type(v) is not bool for v in value.values()):
        raise ValueError("evidence must be explicit booleans")
    return kind(**value)


def validate_binding(binding):
    if (not isinstance(binding, dict)
            or set(binding) not in ({"old_sha256", "new_sha256", "kernel_release"},
                                    {"old_sha256", "new_sha256", "kernel_release", "session_sha256"},
                                    {"old_sha256", "new_sha256", "kernel_release", "session_sha256", "simulation_id"},
                                    {"old_sha256", "new_sha256", "kernel_release", "session_sha256", "simulation_id", "transaction_id"})
            or ("transaction_id" in binding
                and (not isinstance(binding["transaction_id"], str)
                     or not re.fullmatch(r"[0-9a-f]{32}", binding["transaction_id"])))
            or ("simulation_id" in binding
                and (not isinstance(binding["simulation_id"], str)
                     or not re.fullmatch(r"[0-9a-f]{32}", binding["simulation_id"])))
            or ("session_sha256" in binding
                and (not isinstance(binding["session_sha256"], str)
                     or not re.fullmatch(r"[0-9a-f]{64}", binding["session_sha256"])))
            or any(not isinstance(binding[k], str) or not re.fullmatch(r"[0-9a-f]{64}", binding[k])
                   for k in ("old_sha256", "new_sha256"))
            or binding["old_sha256"] == binding["new_sha256"]
            or not isinstance(binding["kernel_release"], str)
            or not binding["kernel_release"].strip()):
        raise ValueError("invalid generation binding")
    return binding


def trusted_journal_path(path):
    """Require a stable, caller-controlled journal directory.

    Reject an obviously replaceable directory chain. The caller must ensure
    ancestor ownership and namespace stability (including sticky ancestors).
    Ancestor owners may be unmapped in a user namespace, so do not infer
    trust from numeric ownership there. SQLite still opens by pathname.
    """
    parent = path.parent.resolve(strict=True)
    uid = os.geteuid()
    for directory in (parent, *parent.parents):
        info = directory.stat()
        if (not stat.S_ISDIR(info.st_mode)
                or (info.st_mode & 0o022
                    and (directory == parent or not info.st_mode & stat.S_ISVTX))):
            raise ValueError("trusted journal directory required")
        if directory == parent and info.st_uid != uid:
            raise ValueError("trusted journal directory required")
    return parent / path.name


def check_reserved_file(path, reserved):
    try:
        current = path.lstat()
    except FileNotFoundError as exc:
        raise ValueError("journal file identity changed") from exc
    if (not stat.S_ISREG(current.st_mode)
            or (current.st_dev, current.st_ino) != (reserved.st_dev, reserved.st_ino)):
        raise ValueError("journal file identity changed")


class Journal:
    """One local SQLite file per transaction, rollback journal + synchronous EXTRA.

    Each append is serialized using BEGIN IMMEDIATE and checks the expected
    revision. Never automatically replay external effects after interruption.
    Local filesystem durability depends on filesystem/OS guarantees.
    """
    def __init__(self, path, *, create=False, environment=None, preflight=None, binding=None):
        self.path = Path(path).absolute()
        if not create and binding is not None:
            raise ValueError("binding only accepted at creation")
        if create:
            if not isinstance(environment, Environment) or not isinstance(preflight, Preflight):
                raise ValueError("environment and preflight required")
            evidence_values(Preflight, asdict(preflight))
            if binding is not None:
                validate_binding(binding)
                if binding["kernel_release"] != environment.running_kernel or environment.target_kernel != environment.running_kernel:
                    raise ValueError("binding kernel mismatch")
            self.path = trusted_journal_path(self.path)
            fd = os.open(self.path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            try:
                reserved = os.fstat(fd)
                check_reserved_file(self.path, reserved)
                self.db = sqlite3.connect(self.path.as_uri() + "?mode=rw", uri=True,
                                          isolation_level=None, timeout=0)
                try:
                    check_reserved_file(self.path, reserved)
                except BaseException:
                    self.db.close()
                    raise
            finally:
                # Close before beginning any SQLite transaction: closing
                # another fd for this inode can release process-owned locks.
                os.close(fd)
        else:
            # mode=rw forbids silently creating missing journals on resume.
            self.db = sqlite3.connect(self.path.as_uri() + "?mode=rw", uri=True,
                                      isolation_level=None, timeout=0)
        try:
            self.db.execute("PRAGMA synchronous=EXTRA")
            # Only a newly reserved file may have its persistent journal mode set.
            # Reopen is validation, not migration: never convert an unrelated WAL DB.
            mode = "PRAGMA journal_mode=DELETE" if create else "PRAGMA journal_mode"
            if self.db.execute(mode).fetchone()[0] != "delete":
                raise ValueError("unsupported journal mode")
            if self.db.execute("PRAGMA synchronous").fetchone()[0] != 3:
                raise ValueError("SQLite EXTRA synchronous mode unavailable")
            if create:
                self.db.execute("BEGIN IMMEDIATE")
                self.db.execute("CREATE TABLE header (id INTEGER PRIMARY KEY CHECK(id=1), "
                                "version INTEGER NOT NULL, environment TEXT NOT NULL, preflight TEXT NOT NULL)")
                self.db.execute("CREATE TABLE events (revision INTEGER PRIMARY KEY, "
                                "event TEXT NOT NULL, evidence TEXT NOT NULL, phase TEXT NOT NULL)")
                self.db.execute("INSERT INTO header VALUES (1,?, ?,?)",
                                (5 if binding is not None and "transaction_id" in binding
                                 else 4 if binding is not None and "simulation_id" in binding
                                 else 3 if binding is not None and "session_sha256" in binding
                                 else 2 if binding is not None else 1,
                                 encode(asdict(environment)), encode(asdict(preflight))))
                if binding is not None:
                    self.db.execute("CREATE TABLE generation_binding (id INTEGER PRIMARY KEY CHECK(id=1), value TEXT NOT NULL)")
                    self.db.execute("INSERT INTO generation_binding VALUES (1,?)", (encode(binding),))
                self.db.commit()
                # Persist the directory entry as well as the database contents.
                dfd = os.open(self.path.parent, os.O_RDONLY | os.O_DIRECTORY)
                try:
                    os.fsync(dfd)
                finally:
                    os.close(dfd)
            self.snapshot()
        except BaseException:
            self.db.close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.db.close()

    def _replay(self):
        rows = self.db.execute("SELECT version,environment,preflight FROM header WHERE id=1").fetchall()
        if len(rows) != 1 or rows[0][0] not in (1, 2, 3, 4, 5):
            raise ValueError("invalid journal header")
        env = Environment(**json.loads(rows[0][1]))
        preflight = evidence_values(Preflight, json.loads(rows[0][2]))
        if rows[0][0] in (2, 3, 4, 5):
            binding = self._binding()
            if (("session_sha256" in binding) != (rows[0][0] in (3, 4, 5))
                    or ("simulation_id" in binding) != (rows[0][0] in (4, 5))
                    or ("transaction_id" in binding) != (rows[0][0] == 5)):
                raise ValueError("binding schema mismatch")
            if binding["kernel_release"] != env.running_kernel or env.target_kernel != env.running_kernel:
                raise ValueError("binding kernel mismatch")
        state = Transaction()
        revision = 0
        for seq, event, evidence, phase in self.db.execute(
                "SELECT revision,event,evidence,phase FROM events ORDER BY revision"):
            if seq != revision + 1:
                raise ValueError("journal revision gap")
            state = state.advance(Event[event], evidence_values(Evidence, json.loads(evidence)),
                                  environment=env, preflight=preflight)
            if state.phase.name != phase:
                raise ValueError("journal phase mismatch")
            revision = seq
        return revision, state, env, preflight

    def _binding(self):
        rows = self.db.execute("SELECT value FROM generation_binding WHERE id=1").fetchall()
        if len(rows) != 1:
            raise ValueError("missing generation binding")
        return validate_binding(json.loads(rows[0][0]))

    def generation_binding(self):
        self.db.execute("BEGIN")
        try:
            self._replay()
            version = self.db.execute("SELECT version FROM header WHERE id=1").fetchone()[0]
            return self._binding() if version in (2, 3, 4, 5) else None
        finally:
            self.db.rollback()

    def snapshot(self):
        self.db.execute("BEGIN")
        try:
            revision, state, _, _ = self._replay()
            return revision, state
        finally:
            self.db.rollback()

    def append(self, expected_revision, event, evidence=Evidence()):
        if type(expected_revision) is not int or expected_revision < 0 or not isinstance(event, Event):
            raise ValueError("invalid revision or event")
        evidence_values(Evidence, asdict(evidence))
        self.db.execute("BEGIN IMMEDIATE")
        try:
            revision, state, env, preflight = self._replay()
            if revision != expected_revision:
                raise ValueError("stale transaction revision")
            next_state = state.advance(event, evidence, environment=env, preflight=preflight)
            self.db.execute("INSERT INTO events VALUES (?,?,?,?)",
                            (revision + 1, event.name, encode(asdict(evidence)), next_state.phase.name))
            self.db.commit()
            return revision + 1, next_state
        except BaseException:
            self.db.rollback()
            raise

    def recovery_status(self):
        revision, state = self.snapshot()
        if state.phase in TERMINAL:
            action = "terminal"
        elif state.phase is Phase.STAGED:
            action = "staged_no_effect"
        else:
            action = "independent_observation_required"
        return {"revision": revision, "phase": state.phase.name, "action": action,
                "automatic_effect_replay": False, "live_activation_supported": False}
