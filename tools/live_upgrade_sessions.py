"""Optional read-only local login session evidence. No display or GPU control.

The sd-login API describes the local systemd login view; it cannot prove
compositor ownership, DRM mastership, resource completeness or continuity.
"""
import ctypes
from dataclasses import dataclass
import os
from pathlib import Path
import re

from live_upgrade_resources import CandidateObservation, Client, PID_NAMESPACE

LABEL = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}")


@dataclass(frozen=True)
class Session:
    session: str
    seat: str
    kind: str
    active: bool
    remote: bool
    seat_active: str

    def validate(self):
        if (any(type(value) is not str or not LABEL.fullmatch(value)
                for value in (self.session, self.seat, self.seat_active))
                or type(self.kind) is not str or self.kind not in ("wayland", "x11")
                or type(self.active) is not bool or self.remote is not False
                or self.active != (self.session == self.seat_active)):
            raise ValueError("unresolved local graphical session")


def validated_memberships(pairs):
    if type(pairs) is not tuple:
        raise ValueError("immutable membership pairs required")
    owners = set()
    for pair in pairs:
        if type(pair) is not tuple or len(pair) != 2:
            raise ValueError("invalid membership pair")
        client, session = pair
        if type(client) is not Client or type(session) is not Session:
            raise ValueError("invalid membership")
        client.validate()
        session.validate()
        if not PID_NAMESPACE.fullmatch(client.namespace) or client in owners:
            raise ValueError("ambiguous membership")
        owners.add(client)
    if len(consistent_memberships(pairs)) != len(pairs):
        raise ValueError("conflicting session or seat observations")
    return set(pairs)


def consistent_memberships(records):
    seats, sessions = {}, {}
    for _, session in records:
        seats.setdefault(session.seat, set()).add(session.seat_active)
        sessions.setdefault(session.session, set()).add(session)
    return tuple(pair for pair in records
                 if len(seats[pair[1].seat]) == 1 and len(sessions[pair[1].session]) == 1)


@dataclass(frozen=True)
class MembershipObservation:
    candidates: CandidateObservation
    memberships: tuple[tuple[Client, Session], ...]
    visibility_gaps: bool

    def validate(self):
        if type(self.candidates) is not CandidateObservation or type(self.visibility_gaps) is not bool:
            raise ValueError("invalid session observation")
        self.candidates.validate()
        pairs = validated_memberships(self.memberships)
        owners = set(self.candidates.clients)
        if any(client not in owners for client, _ in pairs):
            raise ValueError("unobserved client")
        seats = {}
        for _, session in pairs:
            seats.setdefault(session.seat, set()).add(session.seat_active)
        if any(len(active) != 1 for active in seats.values()):
            raise ValueError("conflicting active seat observations")


def observe_membership(observed, *, namespace, identity, lookup, boot):
    """Correlate repeated session queries with the same process and boot."""
    if type(observed) is not CandidateObservation:
        raise ValueError("structured candidates required")
    observed.validate()
    records = []
    initial_boot = boot()
    if (type(namespace) is str and PID_NAMESPACE.fullmatch(namespace)
            and initial_boot is not None and initial_boot == observed.boot_id):
        for client in observed.clients:
            if client.namespace != namespace:
                continue  # Never pass an inner namespace PID to a local API.
            try:
                if identity(client.pid) != client:
                    continue
                first = lookup(client.pid)
                second = lookup(client.pid)
                if type(first) is not Session or first != second or identity(client.pid) != client:
                    continue
                first.validate()
                records.append((client, first))
            except (OSError, ValueError, UnicodeError):
                continue
    if boot() != initial_boot:
        records.clear()
    # Different metadata for the same session or active seat is contradictory.
    records = consistent_memberships(records)
    unresolved = observed.candidate_count - len(records)
    gaps = bool(observed.visibility_gaps or unresolved or not records)
    evidence = MembershipObservation(observed, records, gaps)
    return {"stable_session_memberships": len(records),
            "active_local_graphical_memberships": sum(s.active for _, s in records),
            "unresolved_session_memberships": unresolved,
            "session_observation_visibility_gaps": gaps,
            "display_ownership_verified": False,
            "live_activation_supported": False}, evidence


def reconcile_membership(observed, claims):
    blockers = []
    missing = extra = None
    try:
        if type(observed) is not MembershipObservation:
            raise ValueError("structured membership evidence required")
        observed.validate()
        seen = validated_memberships(observed.memberships)
        claimed = validated_memberships(claims)
    except (TypeError, ValueError, AttributeError):
        blockers.append("invalid_session_evidence")
    else:
        missing, extra = len(seen - claimed), len(claimed - seen)
        if missing:
            blockers.append("observed_session_membership_missing")
        if extra:
            blockers.append("unverified_session_membership_claim")
        if observed.visibility_gaps or observed.candidates.visibility_gaps or len(seen) != observed.candidates.candidate_count:
            blockers.append("session_observation_incomplete")
        if not seen:
            blockers.append("no_session_membership_observed")
    matched = not blockers
    blockers.extend(("compositor_and_drm_master_ownership_unverified",
                     "exhaustive_resource_inventory_unverified",
                     "functional_continuity_unverified"))
    return {"observed_memberships_matched": matched,
            "observed_memberships_missing": missing,
            "unverified_claimed_memberships": extra,
            "blockers": tuple(blockers), "display_ownership_verified": False,
            "live_activation_supported": False}


class LocalSdLogin:
    """Bindings to documented libsystemd APIs; no subprocess, D-Bus mutation,
    or guessed session from user identity. Returned strings are freed."""
    def __init__(self):
        lib = ctypes.CDLL("libsystemd.so.0")
        self.free = ctypes.CDLL(None).free
        self.free.argtypes = [ctypes.c_void_p]
        self.free.restype = None
        out = ctypes.POINTER(ctypes.c_void_p)
        specs = {"sd_pid_get_session": [ctypes.c_int, out],
                 "sd_session_get_seat": [ctypes.c_char_p, out],
                 "sd_session_get_type": [ctypes.c_char_p, out],
                 "sd_session_is_active": [ctypes.c_char_p],
                 "sd_session_is_remote": [ctypes.c_char_p],
                 "sd_seat_get_active": [ctypes.c_char_p, out, ctypes.c_void_p]}
        for name, args in specs.items():
            fn = getattr(lib, name)
            fn.argtypes = args
            fn.restype = ctypes.c_int
            setattr(self, name, fn)

    def string(self, fn, arg, *tail):
        result = ctypes.c_void_p()
        try:
            code = fn(arg, ctypes.byref(result), *tail)
            if code < 0 or not result.value:
                return None
            return ctypes.string_at(result).decode("utf-8", errors="strict")
        finally:
            if result.value:
                self.free(result)

    def lookup(self, pid):
        if type(pid) is not int or not 0 < pid <= 2147483647:
            return None
        sid = self.string(self.sd_pid_get_session, pid)
        if sid is None or not LABEL.fullmatch(sid):
            return None
        key = sid.encode()
        seat = self.string(self.sd_session_get_seat, key)
        kind = self.string(self.sd_session_get_type, key)
        active, remote = self.sd_session_is_active(key), self.sd_session_is_remote(key)
        if seat is None or not LABEL.fullmatch(seat) or active not in (0, 1) or remote not in (0, 1):
            return None
        seat_active = self.string(self.sd_seat_get_active, seat.encode(), None)
        record = Session(sid, seat, kind, bool(active), bool(remote), seat_active)
        record.validate()
        return record


def observe_local_sessions(observed, *, identity, boot):
    """Use only local /proc and the local library, never fixture or remote PIDs."""
    namespace = None
    reader = None
    try:
        namespace = str(Path("/proc/self/ns/pid").readlink())
        me = identity(os.getpid())
        if me is not None and me.namespace == namespace and me.pid == os.getpid():
            reader = LocalSdLogin()
    except (OSError, AttributeError, ValueError):
        pass
    report, evidence = observe_membership(observed, namespace=namespace if reader else None,
                                         identity=identity, lookup=reader.lookup if reader else lambda _: None,
                                         boot=boot)
    report["local_sd_login_available"] = reader is not None
    return report, evidence
