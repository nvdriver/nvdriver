"""Offline logical-resource continuity contract for cooperating adapters.

An inventory is adapter-supplied data, not evidence that arbitrary GPU state
can be exported or restored. No device access or resource migration occurs
here. Real adapters must independently establish the identity, contents and
completeness of each resource, and probe actual application/display behavior.
"""
from dataclasses import dataclass
import hashlib
import json
import re

SHA256 = re.compile(r"[0-9a-f]{64}")
RESOURCE_KINDS = frozenset((
    "session-connection", "application-state", "display-state", "drm-file",
    "drm-lease", "buffer", "dma-buf", "fence", "gpu-context", "gpu-va",
    "cpu-mapping",
))


def label(value):
    if not isinstance(value, str) or not value or len(value) > 256 or not value.isprintable():
        raise ValueError("invalid identity label")
    return value


@dataclass(frozen=True, order=True)
class Client:
    # Process ID plus start tick and namespace identity avoid treating a
    # recycled numeric PID as the original process.
    namespace: str
    pid: int
    start_ticks: int

    def validate(self):
        label(self.namespace)
        if type(self.pid) is not int or self.pid <= 0:
            raise ValueError("invalid process ID")
        if type(self.start_ticks) is not int or self.start_ticks < 0:
            raise ValueError("invalid process start tick")


@dataclass(frozen=True)
class Resource:
    owner: Client
    logical_id: str
    kind: str
    state_sha256: str

    def validate(self):
        if type(self.owner) is not Client:
            raise ValueError("invalid resource owner")
        self.owner.validate()
        label(self.logical_id)
        if self.kind not in RESOURCE_KINDS:
            raise ValueError("unknown resource kind")
        if not isinstance(self.state_sha256, str) or not SHA256.fullmatch(self.state_sha256):
            raise ValueError("missing resource-state identity")


@dataclass(frozen=True)
class Inventory:
    boot_id: str
    session_id: str
    clients: tuple[Client, ...]
    resources: tuple[Resource, ...]
    complete: bool = False

    def fingerprint(self):
        """Canonical identity of an exact, quiesced logical resource set.

        Resource handles can differ across generations; the cooperating
        adapter must map them to these stable logical IDs and obtain an
        independently verified state digest. Digests are not signatures.
        """
        label(self.boot_id)
        label(self.session_id)
        if self.complete is not True:
            raise ValueError("resource inventory incomplete")
        if not isinstance(self.clients, tuple) or not isinstance(self.resources, tuple):
            raise ValueError("immutable inventory tuples required")
        for client in self.clients:
            if type(client) is not Client:
                raise ValueError("invalid client")
            client.validate()
        owners = set(self.clients)
        if len(owners) != len(self.clients):
            raise ValueError("duplicate client identity")
        # A PID cannot refer to multiple start ticks in one observed snapshot.
        if len({(c.namespace, c.pid) for c in owners}) != len(owners):
            raise ValueError("ambiguous process identity")
        resource_keys = set()
        items = []
        for resource in self.resources:
            if type(resource) is not Resource:
                raise ValueError("invalid resource")
            resource.validate()
            if resource.owner not in owners:
                raise ValueError("unknown resource owner")
            key = (resource.owner, resource.logical_id)
            if key in resource_keys:
                raise ValueError("duplicate logical resource identity")
            resource_keys.add(key)
            owner = resource.owner
            items.append([owner.namespace, owner.pid, owner.start_ticks,
                          resource.logical_id, resource.kind, resource.state_sha256])
        payload = {"schema": 1, "boot": self.boot_id, "session": self.session_id,
                   "clients": [[c.namespace, c.pid, c.start_ticks] for c in sorted(owners)],
                   "resources": sorted(items)}
        return hashlib.sha256(json.dumps(payload, sort_keys=True, separators=(",", ":"),
                                         allow_nan=False).encode()).hexdigest()


def continuity_blockers(inventory, expected_sha256, *, functional_probe_passed):
    """Compare exact logical set and require independent functional evidence."""
    blockers = []
    if not isinstance(expected_sha256, str) or not SHA256.fullmatch(expected_sha256):
        blockers.append("baseline_identity_missing")
    try:
        observed = inventory.fingerprint()
    except (AttributeError, TypeError, ValueError):
        blockers.append("resource_inventory_invalid_or_incomplete")
    else:
        if observed != expected_sha256:
            blockers.append("logical_resource_or_client_identity_changed")
    if functional_probe_passed is not True:
        blockers.append("functional_continuity_unverified")
    return tuple(blockers)
