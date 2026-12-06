# RFC: rebootless graphics driver upgrades across Linux environments

Status: **read-only discovery and offline upgrade orchestration**. No live swap,
hardware access, package changes, or certified platform adapter is provided.

## Goal and scope

Replace one active nvdriver generation with another without rebooting the OS,
including a single physical display GPU, preserving the desktop session,
application processes and unsaved state. A brief physical-display interruption
may be acceptable. A second GPU, a VM, X11, KDE, systemd or a specific distro
must not be a prerequisite for the architecture. Linux is the target OS; other
operating systems need their own driver port and protocol implementation.
Support is capability-based, not a GPU or distro whitelist. Preserve existing
installer behavior and performance; never enable an unqualified upgrade path.

## Environment adapter boundary

The following are proposed adapter families, not tested support claims.

| Axis | Examples | Required evidence before activation |
| --- | --- | --- |
| Distribution/package model | pacman (Arch/CachyOS), apt (Debian/Ubuntu), dnf (Fedora/RHEL), zypper (SUSE), NixOS generations, rpm-ostree/bootc deployments, other/manual | Complete package transaction, dependencies, old/new artifact manifests; respect native package locks, immutable generation semantics and rollback |
| Running kernel | distro, LTS, custom; DKMS/prebuilt modules | Exact running release, ABI/vermagic, dependency closure and compatible firmware; do not activate a module built for another kernel |
| Session/display | KWin, Mutter, wlroots, other Wayland compositors, Xorg, headless | Enumerate all sessions, seats, clients, DRM leases, DMA-BUF references, modes and GPU context recovery capabilities |
| Service management | systemd, OpenRC, runit, other | Service/seat dependencies, no hidden global service stop, independent recovery channel |
| Security | Secure Boot, lockdown, module signing, enforced policy | Verify signatures and policy; never disable protections to make an upgrade work |
| Hardware/topology | single GPU, multi-GPU, multiple displays, hybrid, supported GPU architectures | Actual display ownership, device dependencies, resource references and device-specific supported transition |
| Userspace | GL/EGL, Vulkan, CUDA, video, Xwayland, containers, direct DRM | Version-compatible generation and independently verified client recovery; unknown clients block |

Use actual host capabilities and verified adapter evidence. Do not select an
adapter solely from distro name or assume package installation implies runtime
activation. Immutable/atomic deployments may require a reboot by design; no
unsupported live mutation of a deployment. Unknown/inaccessible state blocks
activation, not ordinary installation. Kernel upgrades are a separate problem.

## Proposed architecture and milestones

1. **Stage:** retain old and new signed artifacts, matching libraries and
   firmware. Verify hashes, kernel ABI, security policy, recovery capacity
   and exclusive transaction ownership before touching the running driver.
2. **Quiesce:** negotiate with the compositor and *every* GPU client. Drain
   fences and preserve recoverable state, process identities and session
   connections. Stop new submissions. A software compositor or VKMS alone
   cannot preserve GPU objects or drive the same physical monitor.
3. **Detach/activate:** future qualified adapter releases every relevant
   reference before replacing the module. Never force unload, reset PCI,
   kill clients, stop the display manager or silently reboot. Unknown
   references or unsupported state preservation mean defer. Consider a
   stable front-end / versioned backend architecture as a research direction,
   not an implemented capability.
4. **Restore:** reconstruct or rebind graphics resources and display state,
   validate driver identity and actual rendering/compute, check original
   client processes and unsaved-state fixtures. Commit only after validation.
5. **Recovery:** durable intent journal before each externally visible
   action, independent observation after interruption, no blind replay.
   Restore the old generation and session if feasible; report
   RECOVERY_REQUIRED when rollback cannot be proved. The reference model
   is now backed by an optional persistent journal; no live executor exists.

## Qualification

The offline model exercises transition ordering and conservative gates.
Synthetic adapter tests demonstrate policy portability, not distro or
hardware compatibility. The offline journal tests inject process death before
and after commit at each of the eight transitions. Next extend the read-only
discovery adapters for individual compositor, package, and security systems;
qualify actual adapters in disposable environments before any live executor.
Then qualify using disposable QEMU environments for control-plane behavior,
and dedicated recoverable physical GPUs for actual display and client
continuity. Test matrix includes each package/session/security combination
claimed as supported, multi-seat, lock contention, kernel mismatch,
rollback, CPU fallback, OpenGL/Vulkan/CUDA client recovery, frame continuity,
latency and performance regression. Unsupported cases must return a precise
blocker without mutating the system. Never test a destructive transition on
the active production GPU or bypass AGENTS.md hardware rules.

## Implemented offline foundation

- `tools/live_upgrade_transaction.py`: strict transition and evidence gates.
- `tools/live_upgrade_journal.py`: exclusive journal creation, SQLite rollback
  journal and FULL synchronous commit, expected-revision checks, ordered
  history validation, and recovery classification. Reopen does not replay
  external operations. A nonterminal phase after interruption requires
  independent observation. The SQLite journal is not a global GPU transaction
  lock; a future executor must hold a separate system-wide lock and revalidate
  fresh observations and artifact identity before acting.
- `tools/live_upgrade_artifacts.py`: deterministic SHA-256 manifests of
  explicitly listed regular files. Checks content and kernel-release labels,
  rejects symlink traversal, duplicate records, changed/missing files and
  mismatched labels. Identity checks alone do not certify module ABI, trust,
  signature validity or dependency closure. Do not assume immutable artifacts
  after verification; later activation must independently secure/recheck them.

- `tools/live_upgrade_discovery.py`: read-only Linux discovery of distribution,
  package-command presence, session hints, init, lockdown, NVIDIA module
  holders/refcounts, PCI display/accelerator ownership and IOMMU group hints,
  DRM node and connector ownership, and candidate GPU/DMA-BUF descriptors.
  Match known character-device major/minor identities for visible descriptors
  at alternate paths using metadata only (no GPU opens or ioctls). Missing
  or inaccessible observations are not evidence of zero references. Neither
  path nor device-number matching can establish all mappings, leases,
  namespaces, open-file descriptions or GPU clients. The output never grants
  activation eligibility.
- `tools/live_upgrade_module_plan.py`: inspect staged module metadata using
  the real read-only kmod modinfo command, rechecking artifact identity
  before and after inspection. Derive a deterministic internal hard-dependency
  order and its reverse; reject duplicate normalized names and cycles.
  Report external dependencies, unresolved softdeps, firmware requirements,
  kernel-release mismatches and missing signature metadata. This is a
  candidate plan only: built-in and installed dependency compatibility,
  symbol versions, actual signature trust, softdeps and loaded-module
  ownership are still unqualified. Never execute these orders as commands.
- `tools/live_upgrade_resources.py`: canonical logical inventory of client identity (boot,
  session, PID namespace, PID, process start tick), resource owners, stable
  logical IDs, kinds and state digests. Reject incomplete inventories,
  duplicate identities, recycled PIDs and unexpected/missing/changed
  resources. The contract describes cooperating adapters and synthetic
  fixtures, not a way to read arbitrary GPU contexts. Restoration also
  requires independent functional continuity evidence, not just equal hashes.
- `tools/live_upgrade_simulation.py`: bind the old and new selected-artifact
  manifests to a journal, verify both identities before the simulated
  transition, and exercise an in-memory fixture only. It records intent
  before simulated effects, refuses to restart a nonfresh transaction, and
  records rollback only from independent synthetic observation. A version-1
  unbound journal and version-2 generation-only journal remain readable
  but are rejected by the session-bound simulator. Version 3 additionally
  binds a digest of the expected client/resource inventory, checked before
  quiescence and before recording restored/committed or rolled-back state.
  These hashes are integrity labels, not signed evidence. The synthetic
  fixture can model a Wayland connection, display state, GPU context,
  buffer and unsaved application state, but cannot recover actual objects.
  A real adapter needs an independently observed inventory and functional
  probe, as well as the outstanding real activation and recovery gates.

Run discovery without privilege escalation, module access or service changes:

```sh
python3 -B tools/live_upgrade_discovery.py
```

For a staged directory, provide a JSON mapping relative filenames to
`module`, `firmware` or `userspace`. For example:

```sh
python3 tools/live_upgrade_artifacts.py /path/to/staged-generation \
  --kernel "$(uname -r)" --inventory inventory.json > manifest.json
python3 tools/live_upgrade_artifacts.py /path/to/staged-generation \
  --kernel "$(uname -r)" --verify manifest.json
```

Inspect the module metadata in the same staged directory with:

```sh
python3 tools/live_upgrade_module_plan.py /path/to/staged-generation manifest.json \
  --kernel "$(uname -r)"
```

These commands read staged files only. Preserve both generations and their
manifests; the output reports no live activation eligibility.

Run offline tests (also repeat with Python `-O`):

```sh
python3 -B tests/offline/test_live_upgrade_transaction.py
python3 -B tests/offline/test_live_upgrade_journal.py
python3 -B tests/offline/test_live_upgrade_artifacts.py
python3 -B tests/offline/test_live_upgrade_discovery.py
python3 -B tests/offline/test_live_upgrade_simulation.py
python3 -B tests/offline/test_live_upgrade_module_plan.py
python3 -B tests/offline/test_live_upgrade_resources.py
```

Process-death tests use temporary SQLite databases and synthetic evidence, not
hardware or a power-loss qualification. The existing dev_reload and Stage 1
reload helpers remain unchanged; closing clients or stopping the graphical
session is not session-preserving migration.

## Public design references

- Linux DRM userspace API (hot unplug and reset):
  https://docs.kernel.org/gpu/drm-uapi.html
- DRM client usage statistics (optional driver fdinfo fields, not migration):
  https://docs.kernel.org/gpu/drm-usage-stats.html
- VKMS software-only display:
  https://docs.kernel.org/gpu/vkms.html
- NVIDIA GPU Operator upgrade orchestration (headless reference, not a
  desktop solution):
  https://docs.nvidia.com/datacenter/cloud-native/gpu-operator/latest/gpu-driver-upgrades.html

No proprietary driver logic, private ABI assumptions or performance claims.
The contribution does not change existing driver execution or installer code.
