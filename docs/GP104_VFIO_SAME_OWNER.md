# P104 VFIO DEVINIT under the runtime PCI owner

Reviewed against 527502fc91a28606dcd608909cb48b0b041510e7. This
design targets one cold VFIO session on the measured P104-100. The
existing diagnostic image and its one-attempt owner remain separate.

## Preferred integration point

In [pci_driver.c](../kernel-open/nvidia/pci_driver.c), run the opt-in
stage from nv_rs_probe after nv_rs_pci_open and before
nv_rs_gpu_owner_create. At this point the probe owns the ordinary
nvidia_rs BAR0 mapping with memory decode enabled. The initial DMA mask
is 32-bit and no Rust DMA owner or GPU registry key exists yet.
nv_rs_gpu_owner_create calls KernelGpu::prepare, acquires its DMA
lease and publishes the generation-tagged registry key. The probe
then exposes misc first-open and registers the GPU in RM inventory.
The legacy runtime entry in [adapter_start.rs](../src/nvidia/kernel/adapter_start.rs)
enables Bus Master before locking BAR0 and before sizing VRAM.

Use the existing allowlisted DEVINIT transport and
run_p104_cold_devinit (board-specific parser, PIO and phased
readbacks). Borrow the normal lease's BAR0 through the caller's
existing ownership. Do not request BAR0 a second time. Keep a single
process-context sequencer. An implementation which takes the PCI
access mutex across the sequence must avoid recursive acquisition
through the public nv_rs_pci_read32/write32 functions.

The new opt-in must be mutually exclusive with the existing
diagnostic module-init branch. Restrict it to the measured x86
hypervisor guest, BDF 0000:03:00.0, PF 10de:1b87, subsystem
10de:1237, BOOT0 0x134000a1 and the full live PROM SHA256 already
checked in gp104_cold.c. Before consumption, require D0, a usable
PCI channel, memory decode, BME clear, guest-visible Transactions
Pending clear, cold POST/CSTATUS and the existing PMU baseline.
Keep the same PCI lease and mapping across the completed POST,
GPU owner creation and admission. Revalidate POST bit 1, stable
CSTATUS 0x208 and the completed mailbox before publishing the
owner. Recheck POST/CSTATUS under the GPU operation guard before
Bus Master or the first VRAM/ACR operation. Skip ReBAR resizing in
the experimental path if it cannot be shown to preserve this exact
cold PCI layout. Preserve normal PCI and GPU paths outside the opt-in.

## Failure disposition and runtime admission

The existing fail_lease path marks the lease removed and drops
its reference. The final reference releases the mapping and
disables the PCI function. That path is suitable for a refusal
before consumption. It cannot represent a partial PMU write.
The current diagnostic consumes an attempt before mutation and
takes a permanent module reference. A same-owner integration
needs equivalent retention on an unconfirmed attempt, including
an error after POST and before publication. Its probe/remove
contract must represent a bound PCI lease with no GPU registry
key, RM node or DMA admission. A probe which simply returns an
error releases driver-core ownership. Hot removal and host
recovery remain external boundaries.

The current GP104 scratch preflight deliberately ends first-open
with -EOPNOTSUPP even after recording successful reservation. A
subsequent integration must reuse its clean-owner, stable WPR,
capacity and all-issuer exclusion checks in the continuation,
and keep the exact GpuLease through ACR and retire. Snapshot WPR
before the firmware changes it; after launch, compare the actual
protected interval with the owned span. Gp104ScratchIo has no
production detach callback for this path. Scratch::restore needs
that proof and a verified readback before releasing the span.

The generic legacy ACR helper returns a mailbox if its HALTED loop
expires and the caller ignores load errors. The following legacy
FECS probe can substitute a default golden image size. Those
paths cannot serve as success gates for this experiment. The
archived GP104-specific source in pascal-upstream-db720ba has
probe_gp104_sec2_bind and probe_gp104_sec2_hs. Its physical
sec2-wpr-capture-03 shows signed status zero, SEC2 HALTED and
stable WPR1 [0x1fcd00000, 0x1fcde0000), followed by -EBUSY.
The instance/table cleanup passed. The protected payload was
retained. A runtime continuation requires genuine FECS readiness
and an allocator reservation that excludes the protected payload
and every still-referenced scratch range for their full lifetime.
Verified unload and detach are required before restoring or returning
those ranges to the allocator. The observed stock POST transition
proves the capacity prerequisite on this guest. It establishes no
signed DEVINIT result for nvidia_rs or GP104 FECS readiness.

Nouveau selects the GP102 ACR implementation for GP104 and keeps
WPR active while its loaded firmware is in use. Signed load targets
SEC2. Signed unload is a separate PMU application using the board's
unload firmware and an expected completion mailbox of 0x1d. The
offline retirement fixture still requires disabled WPR and detach
before restoring scratch. [GP104 device selection](https://github.com/torvalds/linux/blob/v6.8/drivers/gpu/drm/nouveau/nvkm/engine/device/base.c#L2126-L2156) · [ACR firmware selection](https://github.com/torvalds/linux/blob/v6.8/drivers/gpu/drm/nouveau/nvkm/subdev/acr/gp102.c#L167-L181) · [ACR lifetime](https://github.com/torvalds/linux/blob/v6.8/drivers/gpu/drm/nouveau/nvkm/subdev/acr/base.c#L70-L158)

## Driver handoff alternative

The existing gp104_vfio_target branch returns from module init
before normal PCI/RM/UVM registration. It suppresses manual bind
attributes; a consumed run pins the module. Its remove callback
removes the attribute, unmaps BAR0, releases the region, disables
the function and drops the PM reference. A later normal probe
does fresh PCI initialization and can attempt ReBAR resizing.
Neither that driver transition nor a new VFIO session has a
recorded before/after POST fingerprint for this card. An in-place
change of phase inside the normal owner avoids those transitions.
Do not infer cross-owner POST preservation from clean release or
from successful stock initialization after a different reset.

## Next bounded integration test

A fault-injected probe fixture can verify the PCI ownership
contract without touching hardware. Cover wrong device/PROM,
initial BME or Transactions Pending, failure before the first
write, partial write, missing mailbox, unstable POST/CSTATUS,
failure after POST before publication, and repeated entry.
Require zero GPU publication and no DMA for each failed case.
With mocked success, require the same lease for the post-readback
and ordinary owner creation. Keep ACR/FECS publication gated
until the checked GP104 firmware path and retirement are wired.

## Executable lifecycle fixture

gp104_probe_owner.c implements the lease transitions and is
compile-checked in the kernel module. The host fixture exercises all
callbacks. The opt-in PCI probe supplies only the cold observer,
DEVINIT executor and POST observer. Publication and runtime callbacks
remain exclusive to the fixture.

The fixture obtains a real nv_rs_pci_open lease over the repository's
fake PCI device and transfers that lease into the lifecycle. A clean
refusal releases it. The write-possible phase is recorded before
calling the transport. Every execution error, invalid POST sample
and failed publication or activation retains that lease in
quarantine. A failure during or after publication withdraws the
endpoints after setting the quarantine phase. A foreign lease
cannot publish or activate this owner.

Publication takes a second DEVINIT sample and installs closed
endpoints. Activation additionally requires WPR match, ACR HALTED,
scratch ownership and FECS readiness from the observer, with a
fresh POST/CSTATUS check immediately before activation. The mailbox
is required through publication; later firmware may reuse it.
No dirty-release API is supplied until verified retirement is
available. A future Linux probe binding must retain the owner
storage and PCI lease through that outcome.

    sh tools/test_pci_bridge.sh

This covers the mocked transition, same-lease checks, loss of PCI
access during callbacks, partial publication and failed activation.
The standalone inspect/run-once path remains the hardware diagnostic.

## Staged ordinary PCI probe

Use the explicit, load-time `gp104_same_owner_target=0000:03:00.0`
only in a dedicated x86 VFIO guest. The current module rejects this
parameter together with `gp104_vfio_target`. It selects the ordinary
nvidia_rs name and nv_rs_probe path for this one PCI function during
synchronous registration. This mode registers no RM/UVM nodes,
ordinary GPU owner, or runtime work. Later rescan/hotplug cannot start
a second attempt.

The probe checks link/D0, exact PCI/subsystem IDs, BME clear, and
guest-visible Transactions Pending clear before claiming an exclusive
BAR0 lease. It skips ReBAR. It pins the device's runtime PM reference
and the module, checks the live PROM digest with the existing
diagnostic transport, and latches possible mutation before running
DEVINIT. The dedicated PCI profile disables manual bind/unbind and
refuses PM resume and AER recovery that could restore Bus Master.
Loss or surprise removal marks the retained lease inaccessible.
After acquisition, even an inconclusive cold check retains the
resources until guest exit. A pre-lease rejection owns no resources.

Read the `same-owner DEVINIT` terminal line. A successful PCI bind
means the lease was retained. Runtime admission is reported separately.

| Stage | Meaning |
| --- | --- |
| 1 | Target, PCI config or lease acquisition rejected before the retained probe |
| 2 | Cold snapshot, ROM or inspect refused; lease quarantined |
| 3 | DEVINIT provider failed; use phase, consumed, core_error, io and last_write |
| 4 | Independent POST/mailbox/CSTATUS readback failed; lease quarantined |
| 5 | POST/mailbox and raw CSTATUS 0x208 confirmed; private generation verified; scratch unavailable, rc=-EOPNOTSUPP |
| 6 | AER or remove made the retained lease inaccessible |
| 7 | Private GPU preparation or generation verification failed after POST |

The branch stops before the existing scratch/WPR path even at stage 5.
The P104 scratch transaction, verified ACR/FECS continuation and
retirement are separate work. There is no guest-side or host-side reset
command in this probe. A clear guest BME or Transactions Pending
sample cannot establish the host reset history or IOMMU exclusivity.
The host IOMMU group and outside ownership are operator prerequisites.

## GP104 signed ACR acceptance and retirement

The gate in [gp104_acr_gate.rs](../src/nvidia/src/gpu/gp104_acr_gate.rs)
runs under one serialized scratch owner. It accepts a staged
Scratch, the pre-existing reservation plan and the image layout.
The transport must attest that the allocator reservation is
registered to this exact lease, that there are no existing
intersecting allocations or mappings, and that the enforced
LiveEngine, RM VideoRegion and UVM/PMA ceilings exclude the whole
reservation. The gate checks the four non-overlapping image and
table intervals against the actual captured scratch span. The
SEC2 instance page must be inside the retained table interval.
A Plan and a caller-supplied address do not establish ownership.

The published P104 run provides input observations for a fixture.
Signed SEC2 returned status zero, CPUCTL 0x10, mailboxes 0/0, and
two WPR snapshots read 01fcd002 01fcdc03 1ffffe04 00000005.
The bind observation was INSTANCE=0x401fcf15. WPR1 covered
[0x1fcd00000, 0x1fcde0000), and selectors 4/5 showed disabled
WPR2. The protected payload was retained after -EBUSY. The
hardware record supplies no positive unload or scratch-release
sample. The fixture models those samples separately.
[Published report at 74e3021](https://github.com/Selten23/nvdriver/blob/74e3021e998cb29bd466df69251b1d6b4ff92b0b/docs/PASCAL_HARDWARE_REPORT.md#2026-12-02--gp104-signed-acr-execution-and-protected-vram).

The gate uses the runtime layout to calculate expected WPR1 and
INSTANCE; it does not reuse addresses from the archived capture.
Each WPR check takes two samples of selectors 2–5. It rejects
unstable data, incorrect selectors, all-ones and BADF. A reversed
range denotes disabled WPR; the inclusive 128 KiB upper block is
converted to a half-open interval.

| ACR stage | Acceptance requirement |
| --- | --- |
| 1 | Same scratch lease, live reservation and exclusion ceilings, exact POST/CSTATUS, and owned layout |
| 2 | Both WPR regions disabled before load |
| 3 | SEC2 HALTED, INSTANCE clear, and context transition idle before bind |
| 4 | Signed SEC2 execution returns status zero |
| 5 | Fresh CPUCTL 0x10, both mailboxes zero, exact owned INSTANCE, and idle context transition |
| 6 | Stable WPR1 equals the expected payload and WPR2 is disabled |
| 7 | Board-specific signed retirement returns success |
| 8 | Both WPR regions are disabled before any scratch restoration |
| 9 | Reservation still enforced, SEC2 HALTED, INSTANCE zero and context transition idle |
| 10 | Existing detach proof succeeds, then the whole saved scratch image is restored and read back |
| 11 | Reservation, SEC2 detach and both WPR regions are checked again after restoration |

Failures preserve the original error and stage, quarantine the
transaction, and block repeat entry. Successful completion
permits the caller to release the restored scratch transaction.
The allocator reservation remains the caller's responsibility.
The GP104 PRAMIN backend has no verified signed retirement/detach callback.
The same-owner probe exposes a separate explicit signed-load step described
below. Stage 5 records verified POST and the private generation. The offline
ACR stage numbers above are a separate namespace and grant no FECS or runtime
admission.

    cargo test --offline -p nv-rs-core gp104
    python3 tests/offline/gp104_preflight_fixture.py
    make modules

## Keep signed ACR active until its separate teardown

The archived proprietary load leaf is now in
[gp104_sec2_bound.rs](../src/nvidia/src/gpu/gp104_sec2_bound.rs).
Its source is probe_gp104_sec2_hs and gp104_run_bound_hs from the
local capture tree over 712c63ec. The corresponding source blobs
are fac7bfb39a985e546c1dfa45abb85c674056a8d8 and
24708c8f4aff97e9b850fbfe6815c71b6b961b84. The leaf prepares the signed HS image and descriptor and decodes the SEC2
bootloader. The full bootstrap uses the same archived GP104 table layout,
instance bind/IRQ acknowledgement and FB/TLB flush ordering. Offline replay
uses an emulated transport and the saved proprietary pack and WPR bytes.

The standalone load-acceptance handle records observed SEC2 and
WPR completion and keeps the scratch in the Protected phase. A
plain scratch restore refuses that phase. A caller may retain the
handle with WPR active. Signed retirement is a separate operation.
Missing retirement support reports ACR stage 7 with -EOPNOTSUPP
from the transport; a still-protected range after a reported
success fails at ACR stage 8. An unavailable FECS provider is
reported separately as ACR stage 12, BootstrapUnavailable. No
successful unload is required for the accepted hold state.

Nouveau v6.8 leaves verified WPR active for Falcon bootstrap and
requests the separate signed unload at teardown. On GP104 the
signed load uses SEC2 and the signed unload uses PMU. Its 0x1d
value is the expected mailbox0 **read after HALTED** for GP104
unload. It is not a value to send to firmware or apply to
proprietary SEC2 load. A future adapter must still verify that
WPR is disabled and every scratch reference is detached.
[Nouveau GP104 ACR](https://github.com/torvalds/linux/blob/v6.8/drivers/gpu/drm/nouveau/nvkm/subdev/acr/gp102.c#L167-L252),
[Nouveau ACR lifecycle](https://github.com/torvalds/linux/blob/v6.8/drivers/gpu/drm/nouveau/nvkm/subdev/acr/base.c#L70-L182),
[Nouveau mailbox check](https://github.com/torvalds/linux/blob/v6.8/drivers/gpu/drm/nouveau/nvkm/falcon/gm200.c#L205-L231).

The Next firmware package 20260319.git217ca6e4-0ubuntu1.1 contains
GP104 aliases to the GP102 unload files. After resolving the links
and decompressing offline, unload_bl is 1280 bytes with SHA256
dcee20bfa564da6a8fadc21dd9e0087d45f630b8b18f8e296954a3b8f0e28173
and ucode_unload is 3328 bytes with SHA256
1f139e5ada193fc191ed9a235a53901076d0008f3ea15ab7ca66d33748ea6a03.
These are independent of the proprietary gp10x pack and were
verified as files only. No PMU unload transport is registered.

The archived GP104 WPR image is identical to the separate stock
emulator image (811008 bytes, SHA256
adebb10f68e695a6bfe28a9ac220a2fde2ba030fa811fd28edf3a28a9763778f).
The replay checks bounded FECS/GPCCS LSB and code/data entries
under SEC2 bootstrap ownership. This establishes their presence in
those archive bytes. Runtime FECS still requires proof that those
same payloads were staged on the real owner, that all scratch
issuers remain excluded for the full runtime, and that the GP104
bootstrap path is connected and verified.

## Private owner after POST

The same-owner probe rechecks the exact PCI identity, memory decode,
disabled bus mastering and clear Transactions Pending after POST. It
creates a managed GPU using an additional reference to the same
exclusive BAR0 mapping. This owner has no LinuxDma context. The existing
exclusive PCI open configures a DMA mask, which allows addressing but
does not enable PCI bus mastering. The normal legacy hardware path
enables bus mastering in adapter_start.rs, before taking its register
operation guard. That path is unreachable from this checkpoint.

With gp104_scratch_preflight_mb unset, a successful owner checkpoint
logs stage 5, rc=-EOPNOTSUPP, private_generation=<nonzero>,
acr=scratch-unregistered and runtime=blocked. Stage 7 reports the
actual errno if private preparation or lookup fails after verified
POST. The same-owner mode retains the original PCI lease under its
existing quarantine policy. The dedicated inspect/run-once path uses
its original driver.

The registry assigns a generation under the normal registry lock.
Only private lookup with that generation and the exact PCI pointer can
acquire a GpuLease. Ordinary acquisition, enumeration, key lookup and
PMA reservation lookup skip private slots. A private instance cannot
enter the public registry or start the C runtime. Remove invalidates
the mapping for new acquisitions, revokes the private generation,
drains the operation mutex and releases the private base. Outstanding
leases defer private GPU destruction. The original PCI reference is
retained independently. Surprise PCI loss blocks private lookup even
before normal remove retires the generation.

## Private scratch reservation and runtime handoff

The same-owner diagnostic can now commit the existing reservation
record on the private GPU. It uses gp104_scratch_preflight_mb,
gp104_scratch_confirmed_fb_mb and the existing read-only
vram_limit_mb_map (or vram_limit_mb) ceiling. The parameters must be
explicitly configured for the experiment. No allocator, PMA descriptor
or GPU inventory row is created by the reservation.

Before sampling and again at commit, the actual RM/engine, UVM VM and
PMA registries must have no prior issuer for this GPU ID. This includes
an engine retaining a failed BAR1 retirement. A private entry fences
RM GPU add, legacy engine activation, UVM page-tree creation and the
legacy PMA descriptor publisher. The specialized GP104 PMA publisher
requires a public key and cannot see the private range. The existing
RM node and UVM lock ordering is retained. The final metadata store
under the registry lock also verifies generation, exact PCI token,
GPU storage identity and removal state.

CSTATUS must equal the preceding verified POST observation and
independently confirmed VRAM size. Readbacks bracket the WPR selector
sequence with POST/CSTATUS. Both WPR regions are sampled twice and the
original indexed word must read back after restoring its selector.
A failed selector restore marks the private reservation record as
quarantined. There are no new writes to scratch VRAM or the WPR
bounds. A missing, too large or fallback-sized configured limit
cannot produce a reservation. The exclusion check uses the real
legacy_vram_window that supplies LiveEngine's downward cursor and
the RM VideoRegion upper bound. PMA allocation is bounded by the
same limit through the descriptor's fb_size_bytes. PMA pin requires
a descriptor carrying the same live owner binding. Stage 8 reports
the admission errno. Stage 9 reports acr=scratch-private and
rc=-EOPNOTSUPP with runtime still blocked. Notes 0x4c470360 and
0x4c470361 give the accepted interval in MiB, with an exclusive end.

Stage 9 is a private reservation with all three issuers fenced.
The live allocator handoff is a separate stage. LiveEngine::activate_legacy
writes BAR1 USERD and clears VRAM while constructing the engine.
RM VideoRegion currently lives in the public GPU facts row.
The existing legacy publisher builds a GV100-style UVM descriptor
and carries no GP104 owner binding. The legacy runtime entry now
rejects a lease with any reservation state before it can take that
path. To complete handoff, the verified runtime needs a GP104
descriptor for the existing register_gp104_scratch publisher,
a same-generation publication transition, and an owner/capacity
transaction covering the engine, RM VideoRegion and UVM PMA. It
must retain the single reservation record on KernelGpu and reuse
the immutable ceiling. It may release the private fence only as
those issuers are made reachable at the accepted generation.
Signed SEC2 and FECS remain separate stages before ordinary activation.

The archived firmware replay also requires SEC2 bootloader bundle
0x011401d8 tags 0x23 and 0x12. The installed 10-record 580.178.04
gp10x.fw contains HS signed image bundle 0x01143150 and PMU bootloader
bundle 0x01143308, but omits those SEC2 entries. With the same WPR
fixture it fails at prepare(Layout). The 26-record archival input
(SHA256 5834596ad86bf41e225f802f914e43a17e2fcd7823ebb50b0d998441994f872c)
and the minimal 12-record input from the independent extractor change
b0fb67a (SHA256 41fcdb551194ee3dfd65232737da81176fc77aa3962a4509d52b6e9b80806739)
both passed the archived leaf replay. The full private bootstrap pins the
minimal input below.

## Explicit signed SEC2 load on the private owner

gp104_same_owner_signed_acr is a distinct default-off opt-in inside the
existing VFIO-only same-owner path. The probe must reach stage 9 first, then
reconfirm POST with the exact original PCI lease after loading the two
inputs. The module requests these files directly, without fallback:

- nvidia-rs/gp104-signed/gp10x.fw, 135832 bytes, SHA256
  41fcdb551194ee3dfd65232737da81176fc77aa3962a4509d52b6e9b80806739.
  This is the 12-record pack from b0fb67a.
- nvidia-rs/gp104-signed/wpr.bin, 811008 bytes, SHA256
  adebb10f68e695a6bfe28a9ac220a2fde2ba030fa811fd28edf3a28a9763778f.
  This is the captured/raw WPR payload. It is padded in CPU memory to
  the archival 0xe0000 allocation width and staged into WPR and shadow.

The paths and digests are part of the diagnostic's input contract.
No files are installed by the probe. The entire archival layout must fit
the private range: WPR at 0x1fcd00000, shadow at 0x1fce00000, HS image at
0x1fcf00000, tables/RAMIN at 0x1fcf10000/0x1fcf15000. RAMIN maps the HS
image at Falcon VA 0x1000 through the archived five-page Pascal V2 tree.
The transport captures PRAMIN, validates the pre-load detached state,
retains the snapshot before the first scratch write, stages four spans
and compares each word. It then flushes FB/TLB, binds while halted,
acknowledges the context transition and starts signed SEC2. Success
requires HALTED, mailbox0/1 zero, the exact instance, idle context
state, the exact WPR1 interval and disabled WPR2, and a final live
private-generation check. All allocations and Falcon tables are VRAM
backed. The probe has no DMA context and leaves Bus Master clear.
That electrical/hardware combination was not tested by this change.

Stage 10 reports an errno; a retained-error marker means the owner
keeps the snapshot and possibly still referenced VRAM. Stage 11,
acr=wpr-held, rc=-EOPNOTSUPP and runtime=blocked means the signed load
was accepted and WPR remains live. 0x4c470390 marks staging entry/
completion, 0x4c470391 reports the acceptance stage on failure, and
0x4c470392/393 report flush/bind/launch phase and status. 0x4c470394/395
report accepted WPR start/exclusive end in 4 KiB units.

The successful hold carries the exact PmaScratchReservation into
register_gp104_scratch. The publisher requires a matching accepted
load, public generation, GPU ID and immutable framebuffer ceiling.
It is unreachable while the slot is private, including after stage 11.
The probe cannot start FECS, register a PMA device, release the
protected backing, or restore snapshot data on uncertain detach.


## Private GP104 LSF v2 PMU FBQ

The opt-in parameter `gp104_same_owner_pmu_preflight=1` selects
same-owner stage 14 after the existing SHA-checked signed ACR path.
The PMU observation and FECS size modes are mutually exclusive.
It revalidates the private lease and held WPR on both sides of the
observation. It reads PMU control, hardware config and the GP104 FBQ
cursors. Neither PMU MMIO nor FBQ memory is written. The existing
WPR check uses its usual selector and restore.

Diagnostic fields

- `4c4703a0` marks the result. 1 means archive layout refused,
  2 means unavailable sample or invalid cursor, 3 means PMU
  control/config differs from the stock observation, and 4 means
  stock-shaped sample but no proved private FBQ binding.
- `4c4703a1` holds the valid bits for the eight registers.
- `4c4703a2` through `4c4703a9` hold control, hardware config,
  HPQ head, LPQ head, HPQ tail, LPQ tail, message head and message
  tail in order.

Stock 580.178.04 selector `0x1f` replay calls `_nv052461rm` with
queue 1 (LPQ, stack argument seven), scratch 0 and a 24-byte ACR
command for both FECS (2) and
GPCCS (3). `_nv052160rm` returns command head base `0x10a4a0`,
tail base `0x10a4b0`, stride 4 and message cursors `0x10a4c8` /
`0x10a4cc`. The stock PMU queue watch shows live cursor movement on
Pascal's banks. The oracle sets ready and WPR registered in software.
With the latter clear, `_nv016743rm` returns 0x56 before either Falcon
command. Stock disassembly at `_nv016743rm+0x173` shows LPQ
for registration as well. `_nv016932rm` resolves WPR region 1 and
the archive offset inside it. The private layout places the archive
at offset zero. The bootstrap replay starts after registration.

A second stock replay starts with the registration bit clear and
supplies only the descriptor outputs (1, 0) as a fixture. The original
code sends function 0 on LPQ with the bit clear. Injecting an OK
firmware reply sets the bit before the FECS bootstrap submission.
Injecting status 0x56 leaves only the region command and produces
0xffff. These are command-path results with emulated firmware replies.
The stock object SHA-256 is
5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b.

The core provider requires fresh INIT in an exclusively bound FBQ,
then a matched, successful region reply before FECS and GPCCS.
A bad or absent reply ends the attempt without issuing later commands.
A command receipt requires a separate Falcon liveness check. The
existing probe has no production `OwnedFbq` implementation. A future
provider must retain the PMU RAMIN/FBIF and the stock-sized
`0x207a00` queue mapping under the same private lease, prove the
GP104 PMU LS start arguments and receive INIT on that mapping.
The archived GP104 bind experiment restored the temporary instance
before returning and contains no INIT. Its observed instance word
`0x401fcd00` resolves to VRAM `0x1fcd00000`. That is the first
page of the protected region in `gp104_sec2_bound::CAPTURE_LAYOUT`.
Reusing the archived placement would overwrite the signed WPR.
The next binding needs a nonoverlapping RAMIN, page table and FBQ
layout in the private reservation.


## Private GP104 PMU FBQ bind

`gp104_same_owner_pmu_bind=1` requires the existing private GP104
reservation and successful signed SEC2 ACR. It is exclusive with
PMU preflight and the FECS size query. PCI config must confirm the
exact function, memory decode, Bus Master clear and no pending PCIe
transactions both before and after the operation. The same private
owner, POST, SEC2 instance/stop state and WPR are revalidated in Rust.
Stage 15 is the bind attempt. Stage 16 means the stopped PMU read back
the exact binding and PCI remained quiescent. The driver still stops
there with `-EOPNOTSUPP` and keeps the private allocation.

For the captured 8 GiB layout, the PMU RAMIN and tables occupy
`[0x1fcaf1000, 0x1fcaf8000)`. The FBQ payload is `0x207a00`
bytes at VA `0x04000000`. Its 520 mapped pages occupy
`[0x1fcaf8000, 0x1fcd00000)` in VRAM. All mapped pages, including
the partial last page, fit in the already excluded range. The
placement rejects overlap with every SEC2 capture span. It refuses
any reservation that does not contain both sets of spans. With the
8 GiB native cursor, at least 6 MiB of reservation is needed.

The table format and stopped-engine bind handshake follow
`db720ba-pascal-pmu-vram-stage17.patch` (SHA-256
`a60969ce3443202fa826d52876c10458efbcfd10256116e30c33bf66cb3c5109`)
and the P104 stage-17 dmesg at notes `4c470110`–`4c470132`.
The prior hardware run used a different, overlapping instance and
then restored it. This path snapshots the new seven table pages and
checks readback before PMU MMIO. It retains the private owner,
snapshot, binding attempt and any unresolved PRAMIN selector fault.
There is no detach or release on error. FBQ pages remain untouched
at bind, and the next stage must initialize them before starting PMU.

`4c4703b0` reports snapshot start (1), verified tables (2) or
accepted bind (3). `4c4703b1` and `4c4703b2` record the table and
FBQ base page numbers. `4c4703b3` and `4c4703b4` record the failed
bind stage and status. `4c4703b5` records the exact accepted instance.

The 580.178.04 selector-0x1f oracle selects `_nv052150rm` for
PMU slot `0x3f0`. Disassembly reduces it to status `0x56`.
The existing GV100 start replays `_nv051841rm` at that slot and
cannot provide the GP104 argument image. Recover the GP104 caller
that provides the LSF v2 light-secure start, its argument bytes and
transfer-index programming before enabling INIT and FBQ traffic.
The bind does not write BOOTVEC, DMEM arguments or CPUCTL start.


## Primary FBQ preparation before cold PMU INIT

`gp104_same_owner_pmu_prepare_fbq=1` selects a separate mode of the same
private bind. It is exclusive with bind-only, PMU preflight, and the FECS
query, and inherits both PCI quiescence snapshots. The mode keeps the
existing placement and snapshots the seven table pages and all 520 mapped
FBQ pages in the same Scratch transaction before its first VRAM write.
The prepared primary FBQ is zeroed, including its private last-page
padding, with its little-endian framebuffer address at `+0x10600`.
The firmware-visible size stays `0x207a00`. The readback includes the
entire staged span. On error the transaction and owner remain retained.
Bind-only continues to stage the seven table pages.

Stock 580.178.04 selector `0x1f` sets `PMU+0x58c=1` in `_nv052502rm`.
The queue selector therefore uses `_nv052416rm` (FBQ). `_nv052179rm`
returns `0x207a00` for both outputs of the one super-surface:
`_nv052522rm` passes the first size to `_nv052601rm` and the second
to `_nv052572rm`. `PMU+0xe88` is a separate policy decision. Stock
surface helper `_nv052584rm` writes the two words obtained from the
memory descriptor to `+0x10600` and `+0x10604`, then requests a 16-byte
flush at `+0x10600`. This is placement and header evidence, not a
capture of the initial GP104 DMEM contents.

A stock instruction replay with fixture descriptor address
`0x1fcaf8000` and a CPU mapping wrote `0080affc01000000` at
`+0x10600`, preserved the following eight bytes, and called the
flush adapter with `(0x10600, 0x10, 0)`. The fixture supplies the
descriptor and CPU mapping; the header stores and flush arguments
come from the original instructions.

The constructor's `PMU+0x3f0` selects `_nv052150rm` and the original
instructions return `0x56`. An offline `_nv016743rm` request for Falcon
0 also returns `0x56` without reaching the PMU or SEC2 submit hooks,
even with emulated ready and registered WPR inputs. The stock
`_nv051860rm+0x50a` dispatch to `_nv043191rm` for Falcon 0 is guarded
by `F_PMU+0x3a7!=0` and `F_PMU+0x650==1`. The constructor replay
yields `0` and `1` respectively. Neither result identifies the live
cold launch path. The GP107 #358 reference calls `pmu_ls_start::load`,
uses its board's BOOTVEC/OS values and programs DMEM before CPU start.
The GP104 provider does not import these inputs. It leaves the
second-surface setup, actual GP104 PMU LS start/transfer arguments,
and fresh INIT acknowledgement gated on further evidence.

The checkpoint is 17 during preparation and 18 after verified bind
and a successful post-operation PCI snapshot. `4c4703c0` distinguishes
snapshot start (1), primary FBQ and table readback (2), and stopped
retained binding (3). The final result is still `-EOPNOTSUPP`.

## Stock evidence for the next GP104 PMU start stage

The physical P104 VFIO retained-FBQ run on `471a92f` reached stage 18
with instance `0x401fcaf1`, PCI quiet, POST `2`, CSTATUS `0x208`, and
WPR held. The reported `retained-fbq` result leaves runtime blocked.

The cold 580.178.04 stock guest trace is
`p104-stock-pmu-b96f4d5c-final/kvm-stock-capture/mmiotrace.txt.gz`
(SHA-256 `e9282fb5c70cd77609d235b6cc4bccdb246873f0c52a081360636ad3c21ee379`).
Line numbers below count uncompressed lines from one.

| Lines | Observation |
| --- | --- |
| 594001–600990 | Between signed SEC2 start and PMU alias start there are no host writes to PMU IMEMC/IMEMD/IMEMT. Both observed writes to PMU engine reset (595596, 595624) write zero. |
| 600951–600955 | PMU transfer-selector writes at `0x10ae00..0x10ae10` are `4, 0, 4, 5, 6`. |
| 600973–600985 | DMEMC `0x0100ffd0` followed by twelve words at DMEMD. The 48 bytes exactly match the existing argument-layout fixture, including the PMU virtual FBQ address. |
| 600986–600991 | BOOTVEC `0x5e00`, CPUCTL `0x50` read and `0x52` write, CPUCTL_ALIAS zero read and `2` write, OS `0x02498436` write. |
| 601002–601015 | PMU IRQ status `0x40`, message tail zero, eight overlapping BAR3 reads covering exactly 60 bytes at FBQ offset `0x10200`, then message tail written to one. The first captured read of message head `1` is later (605653). |

The 60-byte INIT replay uses the observed bytes and retains the private
transport's fresh head/tail check. Stock advertises unit `0x0f`, a
command-memory offset of `0`, length `0x0800`, Falcon value `0x1c24`,
and status zero. Offset zero is a valid allocation base for this GP104
transport.

The pinned GP104 WPR archive gives Falcon 0's boot descriptor at blob
offset `0x8e500`, arguments `argc=1` and `argv=0xffd0`, and LSB BOOTVEC
`0x5e00`. This agrees with the late stock DMEM destination and BOOTVEC.
The private bind branch admitted by `471a92f` asserts and deasserts PMU
engine reset after signed ACR for CPUCTL `0x50`, waits for scrub, and
requires plain HALTED `0x10`. Before adding START, establish that the
authenticated PMU image is resident in this reset epoch, or demonstrate
a same-owner path that preserves the authenticated image while proving
quiescence and completing FBQ bind. Retained WPR and RAMIN alone do
not establish PMU IMEM residency.

The separate `PMU+0xe88` object remains an open policy question. In the
static path `_nv052623rm` can skip it. The separate branch describes
`0x1f5b0` bytes via `_nv052618rm` and maps it via `_nv052625rm`; the
inline branch derives `super_cpu_base + 0x1e79b0`. The selector-`0x1f`
oracle reproduced both with injected policy. The guest MMIO trace
does not identify the selected host allocation branch or the bytes
behind DMA addresses. A stock callback observation at
`_nv052623rm` / `_nv052634rm` / `_nv052625rm` can resolve the selected
descriptor, aperture, size, PMU VA, and timing relative to START.

### Stage 18 reset and residency checkpoint

Use the existing same-owner signed ACR + `pmu-prepare-fbq` opt-in.
Under the same private lease and register lock, the bound-PMU leaf
now emits three passive samples. `4c470400` identifies each sample:

- `1` after admission, just before any reset by the bind leaf.
- `2` after verified reset assertion, deassertion and scrub completion,
  before MMU/instance bind. `3` denotes the branch without a local reset.
- `4` after exact instance and stopped-state readback. The existing
  stage-18 result still requires the final held-WPR and owner checks.

`4c470401..406` are raw CPUCTL, SCTL, BOOTVEC, DMACTL, ENGINE_RESET and
INSTANCE in that order. `4c470407` is the validity bitmap, bit zero
for CPUCTL. Failed reads, all ones and BAD encodings clear their bit
and emit all ones in the value slot. A failure during reset cannot
emit point 2. A missing or unreadable sample provides no evidence for
START. The snapshot adds no writes, and the bind and retained-scratch
cleanup policy are the same in both observed and unobserved modes.

The [Falcon register map](https://github.com/envytools/envytools/blob/master/rnndb/falcon.xml#L347-L401)
documents SCTL as security mode and IMEMC as the physical block
selector. The tag register is tied to the selected block. No verified
read-only GP104 selector or authenticated image digest is available
here. Even observing the expected tag would establish a mapping
attribute, not image identity. A retained BOOTVEC after reset would
likewise establish register retention only. Nouveau's
[reset code](https://github.com/torvalds/linux/blob/v6.8/drivers/gpu/drm/nouveau/nvkm/falcon/gm200.c#L126-L141)
waits for memory scrubbing. This checkpoint does not sample IMEM data,
alter the selector, issue debug commands, write START, or acknowledge
FBQ INIT. A future start candidate needs a verified signed PMU load
in the post-reset epoch or target-specific proof of authenticated
residency through a reset-free bind, plus arguments built from owned
mappings.

[PR #358 at 38e29d9](https://github.com/QuixiAI/nvdriver/blob/38e29d9fef9b89203b972c561431a4137b97424e/src/nvidia/kernel/gp107_firmware.rs#L791-L805)
selects an alternate start doorbell for the staged secure Falcon and
drives graphics bootstrap through its SEC2 provider. That sequence
does not provide an IMEM residency check for the private GP104 PMU
after this bind's reset.

### Stage 20 stopped PMU bind without reset

The physical `4c57162` stage-18 serial log
(`p104-pmu-residency-4c57162/serial.log`, lines 565–592) shows all six
fields valid. Before local reset the tuple is
`50 / 7021 / 5e00 / 1 / 0 / 0`. After reset and before instance bind
it is `10 / 3000 / 0 / 1 / 0 / 0`. Binding changes only INSTANCE in
the last sample. The local reset discards the programmed entry and
security mode observed after signed SEC2.

The new kernel parameter `gp104_same_owner_pmu_preserve_acr=1` is
exclusive with the other PMU and FECS modes. It requires the existing
signed ACR option and private scratch opt-in. The ordinary PCI path
still checks the exact device and quiet PCI before and after the
Rust call. This mode requires the fresh accepted SEC2 session and
protected WPR under the same reservation and private generation,
rereading SEC2's mailboxes and context, with the original scratch
retained on any ambiguous error. It stages the same primary FBQ as
stage 18, and checks the exact halted tuple with zero idle status and
an empty IRQ/context at entry. It rechecks the tuple after the flush,
before context ACK or IRQ clear, and after the exact instance readback.
There is no reset fallback.

The ordered 580.178.04 stock trace gives the closest control:

| Stock lines | Relation to the private experiment |
| --- | --- |
| 595596, 595624 | Reset register writes both leave it at zero. The experiment leaves it untouched. |
| 596180–596194 | FB flush, then ITFEN/DEBUG1/INSTANCE, context ACK and IRQ clear. The retained bind still includes a scoped MMU invalidation and an explicit write/readback of context request `0x10a054`. No host write to that register appears in the stock window. A rejection at this handshake requires separating that difference, without adding reset. |
| 600934–600935, 600951–600964 | Primary FBQ self pointer appears in BAR3, then transfer-index programming and another instance/IRQ sequence. The experiment stages the owned primary FBQ before the single retained bind and leaves transfer indexes untouched. |
| 600973–600991 | Stock DMEM arguments, BOOTVEC, CPUCTL/alias START and OS. The experiment performs none of these writes and leaves the message tail untouched. |

An accepted stopped bind reports `stage=20 rc=-95 pci_quiet=1
acr=wpr-held runtime=blocked`. Require stage-18 FBQ markers
`4c4703c0=1/2/3`, checkpoint `4c470400=1/3/4`, all three validity
masks `0x3f`, the same first five words in all three samples, and
the final instance matching `4c4703b5`. Stage 19 is the incomplete
path. For an admission error, additional raw reads `4c4703e8..3ea`
give SCTL, BOOTVEC and ENGINE_RESET. The module parameter is the entry
point for a future guest harness.

The pinned input archive gives PMU WPR row `0x48`: Falcon ID 0, LSB
`0x44800`, owner 7, non-lazy, version 2, initial status 1 (COPY).
The accepted signed SEC2 command and protected WPR establish provenance
for the handoff, and preserving the halted tuple avoids the known
destructive reset. They do not authenticate the IMEM bytes. The live
per-client completion status has not been captured through an authorized
read path. Even a proven BOOTSTRAP_READY receipt would need to be tied
to the current reset epoch. The next START decision additionally needs
owned PMU DMEM/DMA argument composition and proof of which second
surface policy, if any, this GP104 requires. The physical GP104 block
matches the 48-byte fixture in `reports/gpu-pmu-ls-start-validation.json`
byte for byte. It gives clock word 540000000 Hz and primary PMU VA
`0x04000000`, transfer index 1 and length `0x207a00`. The retained
placement already maps that virtual range. Building a live block
still requires establishing the current clock-domain value and the
rest of the target startup contract; the trace’s clock word is a
capture value. The stage-20 result only
establishes a stopped bind with the observed ACR state preserved.

### Stock-shaped stopped bind after the stage-19 result

The physical `07db5ac` guest log
(`p104-pmu-preserve-07db5ac/serial.log`, lines 565–583) has valid points
1 and 3 with identical preserved state. It then exits stage 19 with
Rust bind stage 4, status `0x40`. It has no point 4. That stage did not
distinguish the old request write, polling reads, or pre-ACK tuple
guard. The log therefore does not identify which condition failed.

The preserved branch now follows the first observed stock bind
(596185–596194) after the already owned MMU flush. In order, it updates
ITFEN and DEBUG1, writes the owned INSTANCE, checks BIND_DONE, observes
BIND_STATE phase 5 (`0x8ed03d` in the capture), issues ACK 2 once, observes
phase 0 with completion set (`0x8e003f`), then clears just the context
IRQ. The second stock bind around 600957 encounters an already complete
context. That fast path cannot authorize the private first bind.
The private branch reads `0x10a054` for ownership checks and accepts zero
or the exact owned instance. It does not write that register. It
requires the exact owned INSTANCE and attached context on final
readback, and checks the protected tuple after each setup write and
before ACK and IRQ clear. Existing reset-path binds are independent.
There is no PMU reset, START, DMEM programming, or INIT acknowledgement
in this experiment.

Failure note `4c4703b3` retains stages 1–5 and adds these preserved
bind substages. `4c4703b4` carries the status.

| Substage | Last operation or gate attempted |
| --- | --- |
| 6, 7 | ITFEN read/write, then preserved tuple and unbound checks |
| 8, 9 | DEBUG1 read/write, then preserved tuple and unbound checks |
| 10, 11 | INSTANCE write, then preserved tuple and ownership checks |
| 12 | BIND_DONE and wait for a fresh phase-5 request |
| 13, 14 | Pre-ACK tuple, ownership and phase checks, then ACK 2 |
| 15 | Wait for completion after ACK |
| 16, 17 | Pre-clear tuple, ownership and completion checks, then clear the context IRQ |
| 5 | Final exact attachment, quiet IRQ, completion and tuple readback |

On rejection, `4c470411..41e` contain one bounded raw snapshot, in
order: IRQ, BIND_DONE, BIND_STATE, attached (`0x10a050`), request
(`0x10a054`), INSTANCE, CPUCTL, SCTL, BOOTVEC, DMACTL, ENGINE_RESET,
IDLESTATE, ITFEN, DEBUG1. `4c470410` is the validity bitmap ordered
the same way. `4c47041f` is the expected instance. A BADF word is
reported raw with its validity bit clear. Failed transport reads use
all ones and also clear their validity bit. These are rejection-time
readbacks and may differ from the value seen on an earlier poll.
The stage-20 success criteria and guest launch mode stay the same.

The physical `168bcb9` guest log
(`p104-stock-bind-168bcb9/serial.log`, lines 581–599) stopped at
substage 11. All fourteen registers were valid. The snapshot recorded
IRQ `8`, BIND_DONE `0`, BIND_STATE `0x008ed03d`, attached `0`, request
`0x401fcaf1` and INSTANCE `0xc01fcaf1` against the written
`0x401fcaf1`. The no-reset CPUCTL/SCTL/BOOTVEC tuple was still exact.
The INSTANCE difference was bit 31 alone. BIND_STATE matches the
first stock pre-ACK sample at line 596191.

Only the preserved first bind can now admit that one bit, after it
has ruled out a pre-existing phase 5 before writing INSTANCE. The
exception applies immediately after the write and again before ACK
only for the exact observed pending word and fresh owned request,
unattached state, context IRQ alone, and zero BIND_DONE. ACK still
requires the preserved tuple. Completion requires phase 0, the
completion bit and exact unflagged INSTANCE and attached readbacks
before IRQ clear. The final readback keeps those checks. Stage 20
still ends with the PMU stopped.

The physical `34f585a` rerun
(`p104-pending-bind-34f585a/serial.log`, snapshot lines 687–705)
stopped at substage 11 again. Its rejection-time reads match all
the pending request fields above. The raw `4c47041c` value is
`IDLESTATE=1`, while CPUCTL/SCTL/BOOTVEC/DMACTL/ENGINE_RESET keep
the preserved values. The previous substage could have refused
this busy bit before reaching its request reads. The later
snapshot does not establish which individual check failed.

After INSTANCE, the immediate check now verifies the owned
instance encoding and absence of foreign state. Zero request
or IRQ is allowed while the context is forming. The bounded
request poll accepts the unchanged incomplete phase-zero
sample from before the write or the captured phase-5 word.
It rejects unavailable reads, a foreign address or IRQ,
unexpected bind state, and completion before ACK. It requires
two complete observations of the exact owned request, context
IRQ alone, zero BIND_DONE and stock phase 5 before ACK. The
observed IDLESTATE bit 0 is permitted during this interval.
Admission, pre-clear completion, and final readback still
require IDLESTATE zero, and completion still requires exact
unflagged INSTANCE and attached readbacks. No START is issued.

### Actual second pre-ACK readback

The physical `8b24abd` run stopped at substage 13, status `0x40`.
The later snapshot in `p104-bind-staggered-8b24abd/serial.log`,
lines 679–695, cannot identify the original failing read. The new
receipt records values returned by the second validation itself,
including short-circuiting. It does not reread registers for this
receipt or print while checking. The later `4c470410..41f` snapshot
remains independent. The stock trace at 596190–596192 shows one
BIND_DONE read, one BIND_STATE read, then ACK 2. This candidate keeps
both private validations and all owner and preservation checks.

| Note | Meaning |
| --- | --- |
| `4c470420` | Cause: 0 incomplete, 1 transport error, 2 unavailable raw word, 3 predicate mismatch |
| `4c470421` | Failed predicate/read, one-based field index, or zero when incomplete |
| `4c470422`, `4c470423` | Attempted and valid masks, ordered like the fields below |
| `4c470424` | Incomplete mask: bit 0 missing owned request, bit 1 missing context IRQ, bit 2 phase 5 not yet observed |
| `4c470425..430` | CPUCTL, SCTL, BOOTVEC, IDLESTATE, DMACTL, ENGINE_RESET, request, attached, INSTANCE, IRQ, BIND_DONE, BIND_STATE |

An unavailable raw word is preserved. Unattempted fields and
transport errors use all ones and are distinguished by the cause
and masks. A hard error during the second pass emits the failing
receipt. A request wait timeout can emit the most recent incomplete
second pass. A complete second pass allows the existing ACK and
leaves no failure receipt.

### Exact IDLESTATE 0x81 during the owned phase-5 request

The physical `54bcf80` run recorded cause 3, field 4, attempted
and valid masks `0xf`. The actual second-pass IDLESTATE was
`0x81`; the later rejection snapshot read `1`. The Falcon
[register map](https://github.com/envytools/envytools/blob/master/rnndb/falcon.xml#L108-L112)
identifies offset `0x04c` as engine-dependent busy status. There
is no GP104-specific meaning established here for bit 7.

The preserved bind can accept the exact captured word `0x81`
only in a pass that proves the fresh stock phase-5 word
`0x008ed03d`, pending INSTANCE for the exact owned address, the
matching request, attached zero, IRQ exactly 8, and BIND_DONE
zero. CPUCTL, SCTL, BOOTVEC, DMACTL and ENGINE_RESET retain their
existing equality checks. A partial request cannot authorize
`0x81`. The repeated pre-ACK validation and the one ACK rule
remain. Admission, pre-clear completion, and final readback
still require zero IDLESTATE and retain the other existing
checks. The runtime remains blocked at stage 20.
