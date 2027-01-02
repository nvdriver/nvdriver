"""Offline end-to-end orchestration with a strictly in-memory fixture.

No live adapter, commands, device access, service control, or real recovery.
The journal's evidence is synthetic; it is never permission to activate a GPU.
"""
from dataclasses import dataclass, field, fields
from typing import Optional
import hashlib
import uuid
import threading
from live_upgrade_artifacts import verify_manifest
from live_upgrade_journal import Journal, encode, TERMINAL
from live_upgrade_resources import Client, Resource, Inventory, validated_fingerprint
from live_upgrade_transaction import Environment, Evidence, Event as E, Phase as P, Preflight


def generation_binding(old_root, old, new_root, new, kernel):
    verify_manifest(old_root, old, kernel)
    verify_manifest(new_root, new, kernel)
    return {"old_sha256": hashlib.sha256(encode(old).encode()).hexdigest(),
            "new_sha256": hashlib.sha256(encode(new).encode()).hexdigest(),
            "kernel_release": kernel}


def create_simulation(path, old_root, old, new_root, new, kernel, *, fixture):
    if type(fixture) is not Fixture:
        raise ValueError("intact simulation fixture required")
    with fixture.claim_lock:
        if fixture.transaction_id is not None:
            raise ValueError("simulation fixture already claimed")
        if not fixture.evidence().old_identity_and_session_restored:
            raise ValueError("intact simulation fixture required")
        binding = generation_binding(old_root, old, new_root, new, kernel)
        binding["session_sha256"] = validated_fingerprint(fixture.inventory)
        binding["simulation_id"] = fixture.simulation_id
        binding["transaction_id"] = uuid.uuid4().hex
        # Explicit simulation-only labels. No host discovery values feed these
        # synthetic preflight flags or a production adapter.
        env = Environment("linux", kernel, kernel, "simulation", "simulation",
                          "simulation", "simulation", "simulation", True)
        checks = Preflight(**{f.name: True for f in fields(Preflight)})
        # Reserve permanently before creating the durable journal. A failed or
        # interrupted creation has uncertain ownership; do not silently reuse it.
        fixture.transaction_id = binding["transaction_id"]
        return Journal(path, create=True, environment=env, preflight=checks, binding=binding)

def sample_inventory():
    compositor = Client("synthetic-namespace", 100, 10)
    application = Client("synthetic-namespace", 101, 11)
    def resource(owner, name, kind):
        return Resource(owner, name, kind, hashlib.sha256(name.encode()).hexdigest())
    return Inventory("synthetic-boot", "synthetic-session", (compositor, application),
                     (resource(compositor, "wayland", "session-connection"),
                      resource(compositor, "display", "display-state"),
                      resource(application, "context", "gpu-context"),
                      resource(application, "buffer", "buffer"),
                      resource(application, "unsaved", "application-state")), True)


@dataclass
class Fixture:
    generation: str = "old"
    clients_quiesced: bool = False
    references_released: bool = False
    session_restored: bool = True
    inventory: Inventory = field(default_factory=sample_inventory)
    functional_probe_passed: bool = True
    simulation_id: str = field(default_factory=lambda: uuid.uuid4().hex)
    transaction_id: Optional[str] = None
    claim_lock: object = field(default_factory=threading.Lock, init=False, repr=False, compare=False)

    def evidence(self, expected_sha256=None):
        # The default is only useful for checking an initial synthetic fixture.
        # All transition/rollback evidence uses the persistent bound baseline.
        try:
            observed = validated_fingerprint(self.inventory)
        except (AttributeError, TypeError, ValueError):
            return Evidence()
        if expected_sha256 is None:
            expected_sha256 = observed
        inventory_matches = observed == expected_sha256
        continuity = inventory_matches and self.functional_probe_passed is True
        return Evidence(clients_quiesced=self.clients_quiesced and inventory_matches,
                        old_references_released=self.references_released and inventory_matches,
                        old_driver_detached=self.generation == "detached",
                        new_identity_verified=self.generation == "new",
                        clients_and_display_restored=self.session_restored and self.generation == "new" and continuity,
                        old_identity_and_session_restored=self.session_restored and self.generation == "old"
                        and not self.clients_quiesced and not self.references_released and continuity)

    def effect(self, event):
        if event is E.BEGIN_QUIESCE:
            self.clients_quiesced = self.references_released = True
            self.session_restored = False
        elif event is E.BEGIN_DETACH:
            self.generation = "detached"
        elif event is E.BEGIN_ACTIVATE:
            self.generation = "new"
        elif event is E.ACTIVATED:
            self.session_restored = True
            self.clients_quiesced = self.references_released = False
        else:
            raise ValueError("not a simulated effect boundary")


class SimulatedInterruption(RuntimeError):
    pass


CHAIN = (E.BEGIN_QUIESCE, E.QUIESCED, E.BEGIN_DETACH, E.DETACHED,
         E.BEGIN_ACTIVATE, E.ACTIVATED, E.VALIDATE, E.COMMIT)
EFFECTS = frozenset((E.BEGIN_QUIESCE, E.BEGIN_DETACH, E.BEGIN_ACTIVATE, E.ACTIVATED))


def run_simulation(journal, fixture, old_root, old, new_root, new, kernel,
                   *, interrupt=None):
    if type(fixture) is not Fixture:
        raise TypeError("simulation fixture required")
    revision, state = journal.snapshot()
    if revision != 0 or state.phase is not P.STAGED:
        raise ValueError("nonfresh journal; do not replay interrupted effects")
    binding = journal.generation_binding()
    if binding is None or "session_sha256" not in binding:
        raise ValueError("generation binding mismatch: session-bound simulation required")
    if binding.get("simulation_id") is None or fixture.simulation_id != binding["simulation_id"]:
        raise ValueError("simulation instance binding mismatch")
    if binding.get("transaction_id") is None or fixture.transaction_id != binding["transaction_id"]:
        raise ValueError("simulation transaction binding mismatch")
    expected = binding["session_sha256"]
    if not fixture.evidence(expected).old_identity_and_session_restored:
        raise ValueError("fixture must start from intact bound old generation")
    generations = {k: v for k, v in binding.items() if k not in ("session_sha256", "simulation_id", "transaction_id")}
    if generation_binding(old_root, old, new_root, new, kernel) != generations:
        raise ValueError("generation binding mismatch")
    for seq, event in enumerate(CHAIN):
        # Reverify actual selected artifact identities before simulated detach,
        # activate, and commit, without asserting ABI or signature parity.
        if event in (E.BEGIN_DETACH, E.BEGIN_ACTIVATE, E.COMMIT):
            if generation_binding(old_root, old, new_root, new, kernel) != generations:
                raise ValueError("generation binding mismatch")
        journal.append(seq, event, fixture.evidence(expected))
        if interrupt == (event, "after_journal"):
            raise SimulatedInterruption(event.name)
        if event in EFFECTS:
            fixture.effect(event)
            if interrupt == (event, "after_effect"):
                raise SimulatedInterruption(event.name)
    return journal.recovery_status()


def reconcile_simulation(journal, fixture):
    """Record only observed synthetic rollback outcome, never perform effects.

    A committed transaction is not reopened. Nonterminal states become
    rollback-required; if the old generation/session cannot be independently
    observed intact, leave the journal unresolved.
    """
    if type(fixture) is not Fixture:
        raise TypeError("simulation fixture required")
    binding = journal.generation_binding()
    if binding is None or "session_sha256" not in binding:
        raise ValueError("bound simulation journal required")
    if binding.get("simulation_id") is None or fixture.simulation_id != binding["simulation_id"]:
        raise ValueError("simulation instance binding mismatch")
    if binding.get("transaction_id") is None or fixture.transaction_id != binding["transaction_id"]:
        raise ValueError("simulation transaction binding mismatch")
    expected = binding["session_sha256"]
    revision, state = journal.snapshot()
    if state.phase in TERMINAL:
        return journal.recovery_status()
    if state.phase is not P.ROLLBACK_REQUIRED:
        revision, state = journal.append(revision, E.FAIL)
    if state.phase is P.ROLLBACK_REQUIRED and fixture.evidence(expected).old_identity_and_session_restored:
        journal.append(revision, E.RESTORE_OLD, fixture.evidence(expected))
    return journal.recovery_status()
