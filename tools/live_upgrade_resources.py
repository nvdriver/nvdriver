"""Offline logical-resource continuity contract for cooperating adapters.

An inventory is adapter-supplied data, not evidence that arbitrary GPU state
can be exported or restored. No device access or resource migration occurs
here. Real adapters must independently establish the identity, contents and
completeness of each resource, and probe actual application/display behavior.
"""
from dataclasses import dataclass
from typing import Optional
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


def validated_fingerprint(inventory):
    """Require the actual structured snapshot, not an adapter's digest method.

    This is data validation inside a cooperative process, not authentication
    of the adapter or protection against arbitrary Python code execution.
    """
    if type(inventory) is not Inventory:
        raise ValueError("structured resource inventory required")
    return inventory.fingerprint()


def continuity_blockers(inventory, expected_sha256, *, functional_probe_passed):
    """Compare exact logical set and require independent functional evidence."""
    blockers = []
    if not isinstance(expected_sha256, str) or not SHA256.fullmatch(expected_sha256):
        blockers.append("baseline_identity_missing")
    try:
        observed = validated_fingerprint(inventory)
    except (AttributeError, TypeError, ValueError):
        blockers.append("resource_inventory_invalid_or_incomplete")
    else:
        if observed != expected_sha256:
            blockers.append("logical_resource_or_client_identity_changed")
    if functional_probe_passed is not True:
        blockers.append("functional_continuity_unverified")
    return tuple(blockers)

BOOT_ID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
PID_NAMESPACE = re.compile(r"pid:\[[1-9][0-9]*\]")


@dataclass(frozen=True)
class CandidateObservation:
    """Read-only, non-atomic proc observations. Never a complete GPU inventory."""
    boot_id: Optional[str]
    clients: tuple[Client, ...]
    candidate_count: int
    visibility_gaps: bool
    drm_device_pairs: tuple[tuple[Client, str], ...] = ()
    drm_topology_consistent: bool = False
    drm_file_pairs: tuple[tuple[Client, str, int], ...] = ()
    drm_file_visibility_gaps: bool = True

    def validate(self):
        if (self.boot_id is not None and
                (type(self.boot_id) is not str or not BOOT_ID.fullmatch(self.boot_id))):
            raise ValueError("invalid observed boot identity")
        if (type(self.clients) is not tuple or type(self.candidate_count) is not int
                or self.candidate_count < len(self.clients)
                or type(self.visibility_gaps) is not bool):
            raise ValueError("invalid candidate observation")
        for client in self.clients:
            if type(client) is not Client:
                raise ValueError("invalid observed client")
            client.validate()
            if not PID_NAMESPACE.fullmatch(client.namespace):
                raise ValueError("invalid observed PID namespace")
        if len({(c.namespace, c.pid) for c in self.clients}) != len(self.clients):
            raise ValueError("ambiguous observed client")
        if type(self.drm_topology_consistent) is not bool:
            raise ValueError("invalid topology observation")
        pairs = validated_device_pairs(self.drm_device_pairs)
        owners = set(self.clients)
        if any(client not in owners for client, _ in pairs):
            raise ValueError("device pair has no observed client")
        if pairs and not self.drm_topology_consistent:
            raise ValueError("device pairs require consistent topology")
        files = validated_file_pairs(self.drm_file_pairs)
        if type(self.drm_file_visibility_gaps) is not bool:
            raise ValueError("invalid DRM file visibility")
        if any((client, bdf) not in pairs for client, bdf, _ in files):
            raise ValueError("DRM file has no observed device association")


def reconcile_candidate_clients(observed, inventory):
    """Cross-check adapter inventory against independently observed candidates.

    A matched subset is not proof of exhaustive enumeration, resource ownership,
    an unchanged resource set, seat membership, or functional continuity.
    Return counts only; never authorize a live transition.
    """
    blockers = []
    missing = extra = None
    matched = False
    try:
        if type(observed) is not CandidateObservation:
            raise ValueError("structured observation required")
        observed.validate()
        validated_fingerprint(inventory)
    except (TypeError, ValueError, AttributeError):
        blockers.append("invalid_candidate_or_adapter_inventory")
    else:
        if observed.boot_id is None or observed.boot_id != inventory.boot_id:
            blockers.append("observed_boot_mismatch")
        if observed.visibility_gaps or len(observed.clients) != observed.candidate_count:
            blockers.append("candidate_observation_incomplete")
        seen, claimed = set(observed.clients), set(inventory.clients)
        missing, extra = len(seen - claimed), len(claimed - seen)
        if missing:
            blockers.append("observed_candidate_missing_from_inventory")
        if not seen:
            blockers.append("no_candidate_identity_observed")
        matched = not blockers
        # Additional logical clients may be legitimate (e.g. a session
        # participant without a GPU fd). They require independent evidence.
        if extra:
            blockers.append("adapter_only_clients_need_independent_evidence")
    blockers.extend(("device_and_seat_ownership_unverified",
                     "exhaustive_resource_inventory_unverified",
                     "functional_continuity_unverified"))
    return {"observed_candidates_matched": matched,
            "observed_candidates_missing": missing,
            "adapter_clients_without_observed_gpu_evidence": extra,
            "blockers": tuple(blockers), "ownership_complete": False,
            "live_activation_supported": False}

PCI_IDENTITY = re.compile(r"[0-9a-fA-F]{4,8}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]")


def canonical_pci_identity(bdf):
    if type(bdf) is not str or not PCI_IDENTITY.fullmatch(bdf):
        raise ValueError("invalid PCI identity")
    domain, bus, slot = bdf.lower().split(":")
    return f"{int(domain, 16):04x}:{bus}:{slot}"


def validated_device_pairs(pairs):
    if type(pairs) is not tuple:
        raise ValueError("immutable device pairs required")
    result = set()
    for pair in pairs:
        if type(pair) is not tuple or len(pair) != 2:
            raise ValueError("invalid device pair")
        client, bdf = pair
        if type(client) is not Client or type(bdf) is not str or not PCI_IDENTITY.fullmatch(bdf):
            raise ValueError("invalid device identity")
        client.validate()
        if not PID_NAMESPACE.fullmatch(client.namespace):
            raise ValueError("invalid observed PID namespace")
        canonical = (client, canonical_pci_identity(bdf))
        if canonical in result:
            raise ValueError("duplicate device pair")
        result.add(canonical)
    return result


def reconcile_drm_device_claims(observed, claims):
    """Check observed DRM associations against adapter claims, not authorization."""
    blockers = []
    missing = extra = None
    try:
        if type(observed) is not CandidateObservation:
            raise ValueError("structured observation required")
        observed.validate()
        seen = validated_device_pairs(observed.drm_device_pairs)
        claimed = validated_device_pairs(claims)
    except (TypeError, ValueError, AttributeError):
        blockers.append("invalid_drm_device_evidence")
    else:
        missing, extra = len(seen - claimed), len(claimed - seen)
        if missing:
            blockers.append("observed_drm_device_pair_missing")
        if extra:
            blockers.append("unverified_adapter_device_pair")
        if not seen:
            blockers.append("no_drm_device_pair_observed")
        if (observed.visibility_gaps or not observed.drm_topology_consistent
                or len(observed.clients) != observed.candidate_count):
            blockers.append("drm_observation_incomplete")
        if set(observed.clients) - {client for client, _ in seen}:
            blockers.append("candidate_without_drm_association")
    blockers.extend(("exact_device_and_seat_ownership_unverified",
                     "exhaustive_resource_inventory_unverified",
                     "functional_continuity_unverified"))
    return {"observed_pairs_missing": missing, "unverified_claimed_pairs": extra,
            "blockers": tuple(blockers), "ownership_complete": False,
            "live_activation_supported": False}

def validated_file_pairs(pairs):
    if type(pairs) is not tuple:
        raise ValueError("immutable file pairs required")
    result = set()
    for pair in pairs:
        if type(pair) is not tuple or len(pair) != 3:
            raise ValueError("invalid DRM file pair")
        client, bdf, file_id = pair
        canonical = next(iter(validated_device_pairs(((client, bdf),)))) + (file_id,)
        if type(file_id) is not int or not 0 <= file_id < 2**64 or canonical in result:
            raise ValueError("invalid or duplicate DRM file identity")
        result.add(canonical)
    return result


def reconcile_drm_file_claims(observed, claims):
    """Cross-check a non-atomic, boot-local observed DRM file subset.

    The same file object may have several holders. This does not establish
    DRM mastership or identify the compositor's complete resources.
    """
    blockers = []
    missing = extra = None
    try:
        if type(observed) is not CandidateObservation:
            raise ValueError("structured observation required")
        observed.validate()
        seen = validated_file_pairs(observed.drm_file_pairs)
        claimed = validated_file_pairs(claims)
    except (TypeError, ValueError, AttributeError):
        blockers.append("invalid_drm_file_evidence")
    else:
        missing, extra = len(seen - claimed), len(claimed - seen)
        if missing:
            blockers.append("observed_drm_file_claim_missing")
        if extra:
            blockers.append("unverified_drm_file_claim")
        if not seen:
            blockers.append("no_drm_file_identity_observed")
        if (observed.visibility_gaps or observed.drm_file_visibility_gaps
                or not observed.drm_topology_consistent or observed.boot_id is None
                or len(observed.clients) != observed.candidate_count):
            blockers.append("drm_file_observation_incomplete")
        if set(observed.clients) - {client for client, _, _ in seen}:
            blockers.append("candidate_without_drm_file_identity")
    matched = not blockers
    blockers.extend(("compositor_and_drm_master_ownership_unverified",
                     "exhaustive_resource_inventory_unverified",
                     "functional_continuity_unverified"))
    return {"observed_file_claims_matched": matched, "observed_file_claims_missing": missing,
            "unverified_claimed_files": extra, "blockers": tuple(blockers),
            "display_ownership_verified": False, "live_activation_supported": False}
