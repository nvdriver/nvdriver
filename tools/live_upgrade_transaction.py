"""Offline rebootless-upgrade protocol, not a hardware activation tool.

No OS mutations, commands or GPU access. A future adapter must independently
collect the evidence; this model cannot certify that an upgrade is safe.
"""
from dataclasses import dataclass, fields, replace
from enum import Enum, auto


class Phase(Enum):
    STAGED = auto()
    QUIESCING = auto()
    QUIESCED = auto()
    DETACHING = auto()
    DETACHED = auto()
    ACTIVATING = auto()
    ACTIVE = auto()
    VALIDATED = auto()
    COMMITTED = auto()
    ROLLBACK_REQUIRED = auto()
    ROLLED_BACK = auto()
    ABORTED = auto()
    RECOVERY_REQUIRED = auto()


@dataclass(frozen=True)
class Environment:
    os_family: str
    running_kernel: str
    target_kernel: str
    architecture: str
    package_backend: str
    session_backend: str
    service_backend: str
    security_backend: str
    adapter_qualified: bool = False


@dataclass(frozen=True)
class Preflight:
    package_transaction_staged: bool = False
    artifacts_and_dependencies_verified: bool = False
    module_abi_and_signatures_verified: bool = False
    rollback_artifacts_verified: bool = False
    recovery_channel_verified: bool = False
    all_gpu_clients_accounted_for: bool = False
    session_preservation_supported: bool = False
    topology_supported: bool = False
    exclusion_lock_held: bool = False


@dataclass(frozen=True)
class Evidence:
    clients_quiesced: bool = False
    old_references_released: bool = False
    old_driver_detached: bool = False
    new_identity_verified: bool = False
    clients_and_display_restored: bool = False
    old_identity_and_session_restored: bool = False


def missing_preflight(environment, checks):
    """Report all blockers; names are labels, not evidence of compatibility."""
    missing = []
    if environment.os_family != "linux":
        missing.append("unsupported_os")
    if (not environment.running_kernel.strip()
            or environment.running_kernel != environment.target_kernel):
        missing.append("kernel_mismatch")
    for name in ("architecture", "package_backend", "session_backend",
                 "service_backend", "security_backend"):
        value = getattr(environment, name)
        if not value.strip() or value.strip().lower() == "unknown":
            missing.append(name)
    if environment.adapter_qualified is not True:
        missing.append("adapter_not_qualified")
    missing.extend(f.name for f in fields(checks)
                   if getattr(checks, f.name) is not True)
    return tuple(missing)


class Event(Enum):
    BEGIN_QUIESCE = auto()
    QUIESCED = auto()
    BEGIN_DETACH = auto()
    DETACHED = auto()
    BEGIN_ACTIVATE = auto()
    ACTIVATED = auto()
    VALIDATE = auto()
    COMMIT = auto()
    FAIL = auto()
    RESTORE_OLD = auto()
    RECOVERY_FAILED = auto()


@dataclass(frozen=True)
class Transaction:
    phase: Phase = Phase.STAGED

    def advance(self, event, evidence=Evidence(), *, environment=None,
                preflight=None):
        """Reference model: record intent before a future adapter acts."""
        phase = self.phase
        if phase in (Phase.COMMITTED, Phase.ROLLED_BACK, Phase.ABORTED,
                     Phase.RECOVERY_REQUIRED):
            raise ValueError("terminal transaction")
        if event is Event.FAIL:
            if phase is Phase.ROLLBACK_REQUIRED:
                raise ValueError("rollback outcome still unknown")
            return replace(self, phase=(Phase.ABORTED if phase is Phase.STAGED
                                        else Phase.ROLLBACK_REQUIRED))
        if phase is Phase.ROLLBACK_REQUIRED:
            if event is Event.RECOVERY_FAILED:
                return replace(self, phase=Phase.RECOVERY_REQUIRED)
            if (event is Event.RESTORE_OLD
                    and evidence.old_identity_and_session_restored is True):
                return replace(self, phase=Phase.ROLLED_BACK)
            raise ValueError("rollback not verified")
        if phase is Phase.STAGED and event is Event.BEGIN_QUIESCE:
            if environment is None or preflight is None:
                raise ValueError("preflight missing")
            blockers = missing_preflight(environment, preflight)
            if blockers:
                raise ValueError("blocked: " + ", ".join(blockers))
        transitions = {
            (Phase.STAGED, Event.BEGIN_QUIESCE): (Phase.QUIESCING, ()),
            (Phase.QUIESCING, Event.QUIESCED): (
                Phase.QUIESCED, (evidence.clients_quiesced,)),
            (Phase.QUIESCED, Event.BEGIN_DETACH): (
                Phase.DETACHING, (evidence.clients_quiesced,
                                  evidence.old_references_released)),
            (Phase.DETACHING, Event.DETACHED): (
                Phase.DETACHED, (evidence.old_driver_detached,)),
            (Phase.DETACHED, Event.BEGIN_ACTIVATE): (Phase.ACTIVATING, ()),
            (Phase.ACTIVATING, Event.ACTIVATED): (
                Phase.ACTIVE, (evidence.new_identity_verified,)),
            (Phase.ACTIVE, Event.VALIDATE): (
                Phase.VALIDATED, (evidence.new_identity_verified,
                                  evidence.clients_and_display_restored)),
            (Phase.VALIDATED, Event.COMMIT): (
                Phase.COMMITTED, (evidence.new_identity_verified,
                                  evidence.clients_and_display_restored)),
        }
        step = transitions.get((phase, event))
        if step is None or not all(item is True for item in step[1]):
            raise ValueError("invalid transition or missing evidence")
        return replace(self, phase=step[0])
