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
   references or unsupported state preservation mean defer. The isolated
   stable-frontend / versioned-backend host model below exercises logical
   handle continuity, but is not a kernel or physical activation capability.
4. **Restore:** reconstruct or rebind graphics resources and display state,
   validate driver identity and actual rendering/compute, check original
   client processes and unsaved-state fixtures. Commit only after validation.
5. **Recovery:** durable intent journal before each externally visible
   action, independent observation after interruption, no blind replay.
   Restore the old generation and session if feasible. Unverified rollback
   remains ROLLBACK_REQUIRED; a recorded RECOVERY_FAILED event enters
   the terminal RECOVERY_REQUIRED phase. The reference model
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

- `tools/live_upgrade_frontend_model.rs`: standalone Rust host-only model
  with frontend-owned stable logical handles, explicit shared owners and
  outstanding work tickets, backend-local slot bindings, byte-buffer and
  completion-counter state, and staged replacement with model readback
  comparison. Exclusive serialized admission is represented by Rust mutable
  ownership; a real frontend must implement admission and drain across all
  kernel entry points. Failure before commit preserves the old in-memory
  backend; this is not crash recovery, actual GPU migration, a stable DRM
  fd or a loadable kernel module. The counter is not a GPU fence ABI.
  No physical ownership or activation is authorized.
  Run independently: `rustc --edition 2021 --test tools/live_upgrade_frontend_model.rs -o /path/on/test-storage/frontend-model && /path/on/test-storage/frontend-model`.
- `tools/live_upgrade_process_model.rs`: disposable, single-client Rust
  process experiment. The frontend keeps its original client pipes open
  and uses a private Unix socketpair to each separately spawned worker.
  Two separately compiled variants use different in-memory representations
  of one logical buffer. A fixed-size protocol version handshake, bounded
  worker reply deadline and snapshot/restore/readback check precede commit.
  The old worker stays available until the candidate passes; a failed
  candidate is reaped. The test controller exercises exit during restore,
  corrupted state, a missing reply, incompatible protocol and wrong worker
  identity. The old worker is read back again before committing or reporting
  a rejected candidate. A failed active-backend RPC or mismatched old state
  poisons the frontend, prohibiting blind replay or stale rollback. These
  checks do not guarantee the worker stays alive between observations. This is serialized userspace IPC with one
  scalar buffer and completion counter, not a persistent kernel frontend,
  actual GPU memory or fence migration, concurrent admission, an authenticated
  external service, or durable recovery after frontend death. Candidate
  binaries are trusted explicit test fixtures; fault commands are not a
  production interface. No physical display or client continuity is claimed.
  Run on disposable test storage:
  ```sh
  rustc --edition 2021 -D warnings tools/live_upgrade_process_model.rs -o /path/on/test-storage/worker1
  rustc --edition 2021 -D warnings --cfg backend_v2 tools/live_upgrade_process_model.rs -o /path/on/test-storage/worker2
  python3 -B tools/test_live_upgrade_process_model.py /path/on/test-storage/worker1 /path/on/test-storage/worker2
  ```
- `tools/live_upgrade_process_recovery.py`: separate durable single-switch
  experiment for the scalar IPC model, not a live upgrade adapter or a
  replacement for the general SQLite transaction journal. A single-threaded
  supervisor exclusively owns and drains the original client pipes;
  a coordinator never receives raw transport ownership. Exclusive,
  hash-linked records in a trusted
  private directory are synced before dispatch and after the entire reply
  is consumed. Reopen never sends a mutating request. A fresh readback
  verifies boot, frontend process lifetime, pipe identities, active worker
  process lifetime/executable SHA-256 and scalar state against the intent
  and the drained reply. If the supervisor itself loses the frame boundary
  (including a failed observation RPC), it quarantines the fixture transport
  rather than guessing or reading a possibly stale reply. Terminal records are
  historical observations, not permission to operate a new connection.
  Abrupt coordinator exit tests demonstrate both original and candidate
  verification; frontend or active worker loss, inconsistent records and
  changed state require recovery. This does not reconstruct a dead frontend,
  preserve a connection after supervisor death, establish physical GPU
  continuity, or qualify power-loss durability. Run the dedicated
  `tools/test_live_upgrade_process_recovery.py` with the two compiled
  workers and an existing trusted test-storage directory.
- `tools/live_upgrade_process_broker.py`: a single-threaded supervisor-owned
  correlated request experiment. Trusted forked coordinators close their
  inherited copies of the raw pipes and use private Unix packet sockets.
  Each request has an explicit ID; the supervisor completes and drains every
  observation and switch RPC independently of response delivery. Bounded,
  immutable in-memory receipts allow status lookup and identical-request
  deduplication for retained begin/dispatch/reconcile requests; conflicting
  retained IDs and a full ledger are rejected without eviction or replay.
  Status requests are non-retained polls: their own IDs cannot be looked up
  or deduplicated, and do not reserve IDs for future operations. The durable single-switch journal prevents redispatch
  even if the in-memory broker is replaced. Historical receipts do not prove
  current backend health. A fresh broker cannot recover old request IDs;
  it must reconcile the journal. Tests kill a disposable coordinator after
  the observation or switch request is sent and before its reply is drained,
  then verify the exact correlated result and subsequent client operations.
  The supervisor must survive; lost raw transport, supervisor or frontend
  death remain unresolved. No authenticated public interface, multi-client
  admission, power-loss guarantee, GPU migration or kernel continuity is
  established. Fault commands are fixture-only.
- `tools/live_upgrade_multi_client.rs`: Rust test-only multi-client extension
  of the scalar process model. Separate client socketpairs use frontend-assigned
  identities and increasing per-connection request IDs. A serialized registry
  tracks stable handles, explicit shared/private owners, and admitted work
  tickets. Drain blocks new mutations and client registration while admitted
  tickets may complete. It stages one separate replacement worker per logical
  resource, checks every scalar snapshot and rechecks the original group
  before committing under the same lock. Late staging failure preserves the
  entire original group. A disconnected client with pending work or an
  observed active-worker failure poisons the registry instead of guessing
  completion. Tests exercise two concurrent client threads, three resources,
  cross-owner denial, group replacement, post-switch work and last-owner
  cleanup. This is a bounded fixture with serialized RPCs, not parallel GPU
  execution, durable multi-client recovery or production kernel integration.
  It does not implement a common hardware backend, real fences, DMA, DRM
  file preservation, or atomic physical liveness. Run with explicit fixture
  worker binaries built as above:
  ```sh
  rustc --edition 2021 --test -D warnings tools/live_upgrade_process_model.rs -o /path/on/test-storage/multi-test
  NVDRIVER_MODEL_WORKER_1=/path/on/test-storage/worker1 NVDRIVER_MODEL_WORKER_2=/path/on/test-storage/worker2 /path/on/test-storage/multi-test --test-threads=1
  ```
- `tools/live_upgrade_common_backend.rs`: standalone Rust host-only common
  worker experiment. One worker process manages up to 32 typed logical
  objects: scalar buffers with write counters and monotonic completion
  timelines. Two compiled worker variants store data in different
  representations. A versioned fixed-size protocol uses strictly increasing
  request IDs, bounded response deadlines and typed enumeration. The test
  frontend independently maintains expected logical state, owner sets and
  outstanding tickets; a complete ordered inventory readback is compared
  against this registry, not solely against a worker's claimed success.
  New work is refused while draining; existing tickets must finish or be
  cancelled by their owners before switching. Cancellation removes an
  unexecuted ticket without changing resource state. A candidate restores all objects and is checked for omitted,
  extra, corrupted or wrong-type state, incompatible version, wrong reply
  ID and exit during restore. The original is rechecked at the commit
  boundary. Failure of the original poisons the fixture; failure of a
  candidate preserves the verified original. Tests use concurrent client
  threads through a serialized mutex, not actual DRM clients or a new
  socket-facing multi-client service. This is a separate experiment from
  the previous per-resource workers and durable scalar broker, not yet
  integrated with either. It does not implement hardware fences, GPU
  memory, kernel lifetime, power-loss recovery or physical liveness.
  Run independently with explicitly built worker fixtures on test storage:
  ```sh
  rustc --edition 2021 -D warnings tools/live_upgrade_common_backend.rs -o /path/on/test-storage/common1
  rustc --edition 2021 -D warnings --cfg backend_v2 tools/live_upgrade_common_backend.rs -o /path/on/test-storage/common2
  rustc --edition 2021 --test -D warnings tools/live_upgrade_common_backend.rs -o /path/on/test-storage/common-test
  NVDRIVER_COMMON_WORKER_1=/path/on/test-storage/common1 NVDRIVER_COMMON_WORKER_2=/path/on/test-storage/common2 /path/on/test-storage/common-test --test-threads=1
  ```
- `tools/live_upgrade_transaction.py`: strict transition and evidence gates.
- `tools/live_upgrade_journal.py`: exclusive journal creation, SQLite rollback
  journal and EXTRA synchronous commit (including rollback-journal unlink
  directory sync in DELETE mode), expected-revision checks, ordered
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
  holders/refcounts, NVIDIA-only PCI display/accelerator ownership and
  IOMMU group hints (not a complete hybrid-system PCI inventory),
  DRM node and connector ownership, and candidate GPU/DMA-BUF descriptors.
  Match known character-device major/minor identities for visible descriptors
  at alternate paths using metadata only (no GPU opens or ioctls). Missing
  or inaccessible observations are not evidence of zero references. The
  read-only process maps scan adds candidate GPU/DMA-BUF-backed mappings,
  including processes with no observed GPU descriptor; the
  candidate_fd_or_mapping_processes count is deduplicated across sources.
  Descriptor and mapping counters count individual observations, not unique
  resources or open-file descriptions. Mapping-only is not proof that no descriptor
  exists. Missing, inaccessible and malformed map observations are reported
  separately. Paths and virtual addresses are not emitted. The maps device
  column identifies the backing filesystem, not a character device's rdev.
  Path hints cannot establish alias/anonymous mappings, leases, namespaces,
  open-file descriptions or all GPU clients. The output never grants
  activation eligibility. A private structured candidate observation also
  reads each candidate's process start tick and innermost PID namespace/PID
  (using NSpid), checking identity before and after the descriptor/mapping scan
  and checking boot identity across the scan. Missing, changed or ambiguous
  identities remain explicit gaps; CLI output contains only aggregate counts.
  `reconcile_candidate_clients` cross-checks an adapter inventory against these
  independently observed candidates and refuses omitted or recycled owners
  and boot mismatch. This is a non-atomic observation of a subset, not proof
  of quiescence, authoritative device/seat ownership or complete resource
  enumeration. Additional adapter-only clients require independent evidence.
  DRM descriptor attribution uses character-device rdev metadata and checks
  that sysfs class, dev/char and PCI device links agree. It checks the topology
  before and after scanning, discards associations when it changes or is
  unresolved. A caller must separately invoke reconcile_drm_device_claims
  to cross-check observed client/PCI pairs against adapter claims; discovery
  alone does not check claims. Filename hints cannot prove an association; a misleading path
  cannot override rdev evidence. Counts of candidate references and unique
  client/device pairs are separate. This does not establish ownership of
  shared NVIDIA control descriptors, DMA-BUFs, mappings or individual GPU
  resources, nor rule out transient changes between observations.
  The [DRM fdinfo interface](https://docs.kernel.org/gpu/drm-usage-stats.html)
  provides boot-local file-object identifiers. Repeated observations of
  drm-client-id, drm-driver and matching drm-pdev are correlated with the
  descriptor and process identity. The drm_file_reference_observations
  counter counts each stable descriptor observation, including duplicates;
  drm_unique_file_objects counts distinct (PCI device, client ID) pairs;
  drm_shared_file_objects counts objects with more than one observed holder.
  PCI domains are normalized to Linux's minimum-four-digit form.
  Missing fields, mismatched devices or changed IDs are unresolved. This
  deliberately withholds association without drm-pdev even where a driver
  supplies globally unique IDs. These observations are not persistent logical
  handles across generations, and fdinfo cannot establish DRM mastership.
  Restricted debugfs data is not accessed; the master/lease and connector
  ownership contract remains outstanding.
  No observation can grant live activation through this interface.
- `tools/live_upgrade_sessions.py`: optional local login membership observer
  (`live_upgrade_discovery.py --session-observations`). Uses documented
  [sd-login APIs](https://www.freedesktop.org/software/systemd/man/latest/sd-login.html)
  to correlate PID session, seat, graphical type and active-seat state,
  repeating observations and checking the process lifetime and boot. Only
  same-namespace local PIDs are queried; unavailable library, unassigned
  user-service clients, remote sessions, conflicting seat state and changed
  observations remain unresolved. This does not infer membership from UID
  or environment variables. CLI emits aggregate counts, not session IDs or
  private process identities. Matching claims are a subset check, not proof
  of display ownership, DRM mastership, leases, or resource completeness.
  Non-systemd platforms remain unqualified. No activation is authorized.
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
  resources relative to the supplied baseline. A true completeness flag
  does not independently establish exhaustive client or resource enumeration;
  cooperating adapters must prove baseline completeness independently.
  The contract describes synthetic fixtures, not a way to read arbitrary
  GPU contexts. Restoration also
  requires independent functional continuity evidence, not just equal hashes.
- `tools/live_upgrade_simulation.py`: bind the old and new selected-artifact
  manifests to a journal, verify both identities before the simulated
  transition, and exercise an in-memory fixture only. It records intent
  before simulated effects, refuses to restart a nonfresh transaction, and
  records rollback only from independent synthetic observation. A version-1
  unbound journal and version-2 generation-only journal remain readable
  but are rejected by the session-bound simulator. The current version-5
  transaction-bound reconciliation also rejects versions 1–4, which lack
  the required transaction identity. Version 3 additionally
  binds a digest of the expected client/resource inventory, checked before
  quiescence and before recording restored/committed or rolled-back state.
  These hashes are integrity labels, not signed evidence. The synthetic
  fixture can model a Wayland connection, display state, GPU context,
  buffer and unsaved application state, but cannot recover actual objects.
  A real adapter must independently establish inventory completeness; the
  model trusts the supplied completeness flag and compares relative to the
  supplied baseline. A matching digest does not prove that all clients and
  resources were observed. Independent functional probes and the outstanding
  real activation and recovery gates are also required.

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

Version-4 simulation journals bind a caller-provided fixture’s unique simulation ID as well as the generation and inventory digests. A different default fixture cannot close an interrupted transaction. An independent synthetic observation must identify the same simulation instance; the ID is a correlation label, not authentication or physical proof. Version 4 records the instance identity but does not permit version-5 transaction-bound reconciliation; versions 1–4 remain readable.

Version-5 simulation journals additionally bind a unique transaction ID. An in-memory fixture is claimed once under its lock, before journal creation; a failed/uncertain creation must not be silently retried with that fixture. Versions 1–4 remain readable but cannot drive version-5 instance/transaction-bound simulation transitions. These labels correlate synthetic observations and are not authentication or physical proof.

Journal creation sets DELETE mode. Reopen checks the reopened connection’s own journal mode without converting it, refusing a reported non-DELETE mode (including persistent WAL mode on unrelated databases). Connection-local settings on other SQLite connections, such as OFF, are not observable through this check. The durability guarantee therefore requires exclusive cooperating writers; it is not protection against unrelated processes modifying the database. Journal creation requires a caller-owned directory with no group/other write access, and rejects non-sticky group/other-writable ancestors. The caller must establish that ancestor owners and the directory namespace are trusted; numeric ownership of ancestors may be unmapped inside a user namespace. Sticky shared ancestors such as /tmp are permitted under that contract. It retains the exclusively reserved descriptor and checks the pathname identity before and after SQLite opens it, before changing journal mode or creating schema. These checks detect observed replacement, not an atomic SQLite descriptor binding: same-UID or privileged actors capable of swapping paths are outside the contract. Use a stable trusted directory throughout the journal lifetime, including reopen.
