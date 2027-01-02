"""Durable intent/reconciliation for the disposable scalar IPC model only.

The supervisor retains exclusive ownership of the original client transport,
and performs every request/reply itself. Coordinators use a separate broker.
A lost frontend or an ambiguous
in-flight frame requires recovery; this code never sends a switch on reopen.
Records are exclusive, synced files in a private trusted directory. Partial
or inconsistent records fail closed. No kernel or live driver operations.
"""
from dataclasses import asdict
import hashlib
import json
import os
import re
from pathlib import Path
import stat
import uuid

from live_upgrade_discovery import observed_boot_id, read_client_identity
from live_upgrade_journal import trusted_journal_path
from live_upgrade_resources import BOOT_ID, Client, PID_NAMESPACE

PHASES = ("intent", "dispatch", "drained", "resolution")
PROC = Path("/proc")


def digest(path):
    h = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(65536), b""):
            h.update(block)
    return h.hexdigest()


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def identity(pid):
    path = PROC / str(pid)
    before = read_client_identity(path)
    if before is None:
        raise ValueError("process identity unavailable")
    executable = digest(path / "exe")
    if before != read_client_identity(path):
        raise ValueError("process changed during observation")
    return {"client": asdict(before), "executable_sha256": executable}


def transport_identity(connection):
    connection.require_owner()
    return [[info.st_dev, info.st_ino] for info in
            (os.fstat(connection.child.stdin.fileno()), os.fstat(connection.child.stdout.fileno()))]


def observe(connection):
    """Fresh read-only RPC with independently checked process/exe identities."""
    connection.require_owner()
    boot = observed_boot_id(PROC)
    frontend = identity(connection.child.pid)
    reply = connection.call(1)
    if reply[0] != 0 or reply[1] not in (1, 2) or reply[2] == connection.child.pid:
        raise ValueError("active backend unavailable")
    backend = identity(reply[2])
    if not boot or boot != observed_boot_id(PROC) or frontend != identity(connection.child.pid):
        raise ValueError("frontend identity changed")
    return {"boot": boot, "frontend": frontend, "backend": backend, "reply": list(reply),
            "transport": transport_identity(connection)}


def exact_keys(value, keys):
    if type(value) is not dict or set(value) != set(keys):
        raise ValueError("invalid record fields")


def sha256_label(value):
    if type(value) is not str or not re.fullmatch(r"[0-9a-f]{64}", value):
        raise ValueError("invalid executable hash")


def uint(value):
    return type(value) is int and 0 <= value < 2**64


def validate_reply(reply):
    if (type(reply) is not list or len(reply) != 5 or not all(map(uint, reply))
            or reply[0] not in (0, 1, 2) or reply[1] not in (1, 2) or reply[2] == 0):
        raise ValueError("invalid model reply")


def validate_observation(value):
    exact_keys(value, ("boot", "frontend", "backend", "reply", "transport"))
    if type(value["boot"]) is not str or not BOOT_ID.fullmatch(value["boot"]):
        raise ValueError("invalid boot identity")
    for key in ("frontend", "backend"):
        entry = value[key]
        exact_keys(entry, ("client", "executable_sha256"))
        exact_keys(entry["client"], ("namespace", "pid", "start_ticks"))
        client = Client(**entry["client"])
        client.validate()
        if not PID_NAMESPACE.fullmatch(client.namespace):
            raise ValueError("invalid namespace")
        sha256_label(entry["executable_sha256"])
    validate_reply(value["reply"])
    if value["reply"][0] != 0:
        raise ValueError("unverified active reply")
    transport = value["transport"]
    if (type(transport) is not list or len(transport) != 2
            or any(type(pair) is not list or len(pair) != 2
                   or not all(map(uint, pair)) for pair in transport)):
        raise ValueError("invalid transport identity")


def validate_payload(phase, payload):
    if phase == "intent":
        exact_keys(payload, ("transaction", "before", "target_sha256"))
        if type(payload["transaction"]) is not str or not re.fullmatch(r"[0-9a-f]{32}", payload["transaction"]):
            raise ValueError("invalid transaction identity")
        validate_observation(payload["before"])
        sha256_label(payload["target_sha256"])
        if (payload["before"]["reply"][1] != 1 or
                payload["target_sha256"] == payload["before"]["backend"]["executable_sha256"]):
            raise ValueError("invalid initial backend binding")
    elif phase == "dispatch":
        exact_keys(payload, ("may_dispatch",))
        if payload["may_dispatch"] is not True:
            raise ValueError("invalid dispatch intent")
    elif phase == "drained":
        exact_keys(payload, ("reply",))
        validate_reply(payload["reply"])
    else:
        exact_keys(payload, ("status", "observation", "reason"))
        if payload["status"] not in ("ORIGINAL_VERIFIED", "CANDIDATE_VERIFIED", "RECOVERY_REQUIRED"):
            raise ValueError("invalid resolution")
        if payload["observation"] is not None:
            validate_observation(payload["observation"])
        elif payload["status"] != "RECOVERY_REQUIRED":
            raise ValueError("verified resolution requires readback")
        if payload["reason"] not in ("fresh_readback", "unmatched_readback",
                                     "unresolved_in_flight_request", "frontend_or_backend_unavailable"):
            raise ValueError("invalid resolution reason")


def classify_readback(records, current):
    """Compare a fresh (or historical recorded) readback with durable intent."""
    before = records["intent"]["before"]
    same_connection = all(current[key] == before[key] for key in ("boot", "frontend", "transport"))
    same_state = current["reply"][3:] == before["reply"][3:]
    if not same_connection or not same_state:
        return "RECOVERY_REQUIRED"
    drained = records.get("drained")
    if current == before and (
            "dispatch" not in records or
            (drained is not None and drained["reply"] == [1, *before["reply"][1:]])):
        return "ORIGINAL_VERIFIED"
    if (drained is not None and current["reply"][1] == 2
            and current["backend"] != before["backend"]
            and current["backend"]["executable_sha256"] == records["intent"]["target_sha256"]
            and current["reply"] == drained["reply"]):
        return "CANDIDATE_VERIFIED"
    return "RECOVERY_REQUIRED"


class SwitchJournal:
    """One immutable chain per isolated switch; caller serializes access.

    This is not the general upgrade journal or an activation authorization.
    A partially written record is not treated as an absent record. The
    private directory and ancestor namespace must remain trusted.
    """
    def __init__(self, directory):
        self.directory = trusted_journal_path(Path(directory).absolute() / "intent.json").parent
        if self.directory.stat().st_mode & 0o077:
            raise ValueError("private fixture journal directory required")

    def path(self, phase):
        if phase not in PHASES:
            raise ValueError("invalid phase")
        return self.directory / (phase + ".json")

    def load(self):
        records = {}
        previous = None
        absent = False
        for phase in PHASES:
            path = self.path(phase)
            try:
                fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            except FileNotFoundError:
                absent = True
                continue
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(stream.fileno())
                if ((absent and phase != "resolution") or not stat.S_ISREG(info.st_mode) or info.st_size > 16384
                        or info.st_uid != os.geteuid() or info.st_mode & 0o077):
                    raise ValueError("invalid journal record")
                raw = stream.read(16385)
            data = json.loads(raw)
            if (not isinstance(data, dict) or set(data) != {"phase", "previous", "payload"}
                    or data["phase"] != phase or data["previous"] != previous
                    or encode(data) != raw):
                raise ValueError("invalid journal chain")
            validate_payload(phase, data["payload"])
            records[phase] = data["payload"]
            previous = hashlib.sha256(raw).hexdigest()
        if records and "intent" not in records:
            raise ValueError("missing intent")
        resolution = records.get("resolution")
        if resolution is not None and resolution["status"] != "RECOVERY_REQUIRED":
            if (resolution["reason"] != "fresh_readback"
                    or classify_readback(records, resolution["observation"]) != resolution["status"]):
                raise ValueError("inconsistent verified resolution")
        return records, previous

    def append(self, phase, payload):
        records, previous = self.load()
        # Resolution is allowed after intent alone, or after dispatch with
        # or without a drained reply. No later writes or rewrites.
        if (phase in records or "resolution" in records
                or (phase == "intent" and records)
                or (phase == "dispatch" and tuple(records) != ("intent",))
                or (phase == "drained" and tuple(records) != ("intent", "dispatch"))
                or (phase == "resolution" and "intent" not in records)):
            raise ValueError("invalid journal transition")
        validate_payload(phase, payload)
        raw = encode({"phase": phase, "previous": previous, "payload": payload})
        fd = os.open(self.path(phase), os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "wb") as stream:
            stream.write(raw)
            stream.flush()
            os.fsync(stream.fileno())
        directory = os.open(self.directory, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)

    def begin(self, connection, target):
        connection.require_owner()
        before = observe(connection)
        if before["reply"][1] != 1:
            raise ValueError("expected original backend")
        target_hash = digest(target)
        if target_hash == before["backend"]["executable_sha256"]:
            raise ValueError("candidate must differ")
        self.append("intent", {"transaction": uuid.uuid4().hex,
                               "before": before, "target_sha256": target_hash})

    def dispatch(self, connection, fault=0, *, stop_after_send=False):
        connection.require_owner()
        records, _ = self.load()
        if tuple(records) != ("intent",) or observe(connection) != records["intent"]["before"]:
            raise ValueError("stale intent or unexpected connection")
        self.append("dispatch", {"may_dispatch": True})
        if stop_after_send:
            # Fixture injection only: request sent, reply not drained.
            from test_live_upgrade_process_model import REQUEST
            packet = REQUEST.pack(3, 2, 0, fault)
            connection.quarantined = True
            if connection.child.stdin.write(packet) != len(packet):
                raise OSError("partial fixture request")
            return
        reply = connection.call(3, handle=2, fault=fault)
        self.append("drained", {"reply": list(reply)})

    def reconcile(self, connection):
        """Never dispatch a mutation. Only a clean, retained pipe may be read."""
        connection.require_owner()
        try:
            records, _ = self.load()
            if "intent" not in records:
                raise ValueError("missing durable intent")
        except (OSError, ValueError, TypeError):
            connection.quarantined = True
            raise
        if "resolution" in records:
            result = records["resolution"]
            if result["status"] == "RECOVERY_REQUIRED":
                connection.quarantined = True
            return result
        before = records["intent"]["before"]
        result = {"status": "RECOVERY_REQUIRED", "observation": None}
        if "dispatch" in records and "drained" not in records:
            # Unknown frame boundary; do not read a stale reply or send
            # a second request. Supervisor must quarantine this connection.
            result["reason"] = "unresolved_in_flight_request"
        else:
            try:
                if (transport_identity(connection) != before["transport"]
                        or identity(connection.child.pid) != before["frontend"]):
                    raise ValueError("original connection unavailable")
                current = observe(connection)
                result["observation"] = current
                result["status"] = classify_readback(records, current)
                result["reason"] = "fresh_readback" if result["status"] != "RECOVERY_REQUIRED" else "unmatched_readback"
            except (OSError, ValueError, EOFError, TimeoutError, RuntimeError):
                result["reason"] = "frontend_or_backend_unavailable"
        if result["status"] == "RECOVERY_REQUIRED":
            connection.quarantined = True
        try:
            self.append("resolution", result)
        except (OSError, ValueError, TypeError):
            connection.quarantined = True
            raise
        return result
