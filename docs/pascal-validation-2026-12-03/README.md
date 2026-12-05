# Pascal hardware validation — 2026-12-03

This report covers one Tesla P100 PCIe 16 GB (GP100, 10de:15f8) and one P104-100
(GP104, 10de:1b87). We tested one card at a time with IOMMU enabled.

## P100 runtime and DMA flush

On the isolated runtime branch, the stock driver released the IOMMU mapping
while its address remained programmed in the P100 system-memory flush register.
We gave the runtime its own coherent 4 KiB flush page. In the following runs,
the programmed address matched the new allocation and the previous IOMMU read
fault did not recur. CUDA initialization and device enumeration succeeded. The
primary context still timed out after 30 seconds.

Eight GPFIFO schedule calls returned RM status zero. On the instrumented build
6f1c3a1, the PBDMA interrupt register read zero immediately after 25 of 28
acknowledgements. In the other three observations the same graphics channel
advanced its GET pointer and PBENTRY was present on immediate readback. The
upper PFIFO interrupt remained pending after 11 of the 12 relevant calls. This
establishes that the acknowledgement path runs. It leaves the source of the
repeated events and the context timeout unresolved.

Three controls on NVIDIA 580.178.04 created a context and verified a 4096-byte
device round trip. None of the 562 BAR0 samples from those controls showed a
pending PBDMA interrupt. Polling can miss events between samples.

The same flush-page source change was ported to upstream e15765d in
a5b1bd2fdc371a0156949f9c42f000daedde9cc3. Module compilation and the static
module gate passed. The first hardware attempt on that build stopped at
cuInit=803, before it could exercise the flush-page path. Its module SHA-256
is 58dc788e7e20f6c35ec73ccf733e52c951507a08b4108193dcfbba61444922f8.

### Follow-up on the current upstream base

Setting the module's reported driver version to 580.178.04 matched the CUDA
userspace already installed on the host. On the same build a5b1bd2, CUDA
initialization and enumeration then returned zero. The test stopped at
the Pascal channel address-space query (0xd01, RM status 0x56), matching
the failure stage described in [issue #369](https://github.com/nvdriver/nvdriver/issues/369).
The flush register was updated to the coherent allocation. No DMAR read
failure was logged during this probe.

With 9f44383e6b233bb491fd94a1ab6b69a73bd0e79a, the channel query returned
RM status zero and framebuffer type 2 (sequence 125). The next request
to map its 512-byte USERD range returned RM status 0x56 (sequence 126).
The targeted regression test, module build and static module check passed.
CUDA context creation still returned 801. The module SHA-256 was
62c5e1929fc7f18ee34f1e07c8d1e358b39b095a1e962b5ab0d5aaf975a9863f.

### Owner-scoped framebuffer USERD mapping

With 07d85c4a29ec3b0852468a75e2ed83bc9e37e9b5 on the P100, the 512-byte
0x4e request returned RM status zero and the GPU descriptor mapped successfully.
The subsequent DMA-copy object allocation (class 0xc0b5, CE2) returned RM status
0x40. The stock driver accepted the same CE2 allocation parameters, so the
remaining failure is beyond address-space classification and BAR1 USERD
mapping. CUDA context creation returned 401 and we did not run inference.

This build passed 1175 Rust unit and 17 integration tests, with 150 skipped.
The module build and static checker passed. The tested module SHA-256 was
5391edfa0f93071b187a7a72a71e8b271f3f53421fff1022f9be77698beb69ad.
The test did not cover concurrent VMA revocation or the P104 USERD request.

## P104-100 warm graphics initialization

The baseline is [PR #358](https://github.com/nvdriver/nvdriver/pull/358) revision
38e29d9, based on [PR #332](https://github.com/nvdriver/nvdriver/pull/332).
The author verified CUDA operations on a GTX 1070 (10de:1b81). The observations
below are from a different GP104 board, the P104-100.

With the warm diagnostic build be5641b the FECS BIND completed. We observed the
same register snapshots on two attempts. GR was idle before BIND, before
bundle enable and immediately after bundle enable. The first validated busy
sample followed bundle record 0 (address 0x1000, data 2). All 17 samples through
record 16 remained busy. The first GO_IDLE was record 17 (0x1e100). The snapshots
identify the first observed busy state and leave the reason it persists open.

| Checkpoint | GR_STATUS | GR_ACTIVITY | FIFO_ENGINE_STATUS |
| --- | --- | --- | --- |
| Before BIND, before and after bundle enable | 0x0 | 0x0 | 0x10071007 |
| After first bundle record | 0x1 | 0x00200001 | 0x90071007 |
| Before GO_IDLE | 0x1 | 0x00204001 | 0x90071007 |
| GO_IDLE timeout | 0x1 | 0x01200021 | 0x90071007 |

cuInit returned 100. The build passed 1123 Rust tests, with 167 skipped.
Module compilation and the static gate passed. Its module SHA-256 is
7c4580233d876ebfb6da2bed27a9759fd0a59bec0f59f827148633e2ee34a1f1.

A separate inspect-only reset on P104-100 returned the same PCI identity and
read zero from the VRAM-size register. The DEVINIT probe made zero PMU writes
in that run.

### P104 fault and trap check before bundle cleanup

The follow-up build 0d5f77b read the PFIFO MMU-fault and PGRAPH-trap masks
on the two reproduced GO_IDLE timeouts before closing the bundle port.
The two masks were readable and zero in both attempts. cuInit returned 100.
The samples establish the absence of a pending report at those checkpoints.

The four fake-MMIO fixtures passed. This build also passed 1123 Rust tests
with 167 skipped, module compilation, and the static checker. Its module
SHA-256 was 09e9e03dadcf113a50a41d540133fa0bda1c239a106b4634c87f84d0e29c8f21.
Apply the [fault/trap patch](p104-fault-trap-diagnostic.patch) after the warm
graphics patch below to reproduce tree 3bc3932b90bc02b5631052d600accb7788d7102b.

## Reproducing the diagnostic source trees

Apply each patch to the stated source in an isolated worktree with
git apply --index and verify the resulting git write-tree hash. The tree
hashes were reproduced from the published patch contents locally.

| Patch | Base commit | Tested source commit | Expected tree |
| --- | --- | --- | --- |
| [P100 runtime](p100-runtime-diagnostic.patch) | ee935e18c401943bb84dc3dfee2afb62e79b841e | 6f1c3a1c6a511f7940158245aae4fc3fdc6bb7dd | 8c351e04d1724fceb8bbb8c8f3ad0c91248593d8 |
| [P104 warm graphics](p104-warm-graphics-diagnostic.patch) | 38e29d9fef9b89203b972c561431a4137b97424e | be5641b059b4c4335fc5964be8e6a95c105b6c62 | dd06854df89122910bbb386c083bd78353ca584d |
| [P104 deferred PFIFO](p104-defer-scratch-pfifo-diagnostic.patch) | cc4173bdd5ac4160bbc3018e932d491e469a2c4b | 9a972c69dfcb53a4b7f09d34847a1f0d40e9ad19 | cfbd6e8d45ddfa11e94fe2200300006655ba8244 |

If the deferred-PFIFO base commit is unavailable, reconstruct its tree
`ddfced80bc7e4746bcd3294204f346c893f4ae3d` from the exact PR #358
commit `38e29d9fef9b89203b972c561431a4137b97424e` with these patches
in order:

1. [Warm graphics](p104-warm-graphics-diagnostic.patch)
2. [Fault and trap](p104-fault-trap-diagnostic.patch)
3. [FECS and GPCCS](p104-fecs-gpccs-diagnostic.patch)
4. [Pre-GO_IDLE](p104-pre-go-idle-diagnostic.patch)
5. [First bundle](p104-first-bundle-diagnostic.patch)
6. [GR privileged pages](p104-gr-privileged-pages-diagnostic.patch)

The P100 tree includes prior BAR1 and copy-engine work from the community,
including [PR #246](https://github.com/nvdriver/nvdriver/pull/246) and
[PR #286](https://github.com/nvdriver/nvdriver/pull/286). It also includes the
USERD, channel and runlist changes used for this test. The P104 patch is
relative to the contributor's exact PR #358 tree.

Both PCI functions were returned to NVIDIA 580.178.04 after the hardware
runs. CUDA context creation and model inference on nvdriver remain open.

## PR #382 review follow-up

The live driver source changes separate USERD remap from runtime revocation,
retain BAR1/DMA owners when teardown cannot be verified, preserve the GP102
fallback, and reject oversized Pascal groups before allocating a channel.
The P100 flush-page owner releases its allocation only after confirming
bus mastering is disabled, pending PCIe transactions have drained, and
the device reports the flush register cleared. Conflicting owner state
remains blocked for recovery.

See the [P100 USERD follow-ups](p100-userd-review.md) and
[P104 follow-up](p104-pre-go-idle.md#review-corrections-for-pr-382) for corrective
patches to the historical diagnostic trees.

The merged core test suite ran 1284 passing tests with 150 ignored. The
USERD C fixture and four stock capture tests passed. The final driver
sources at `97adbb6c8f3a8d34d66c96aa6fdb75007efd8cf8` built for
Linux 7.0.0-44-generic and passed the kernel module static gate. The host
configuration did not enforce IBT in that gate. Module SHA-256:
354528f9ebd05465c2b55011489821ad8cb4347dafbe8c01293aa62ff2548290.
The final review changes have no hardware test results.

The Greptile follow-up waits for both BAR flush bits to clear and adds a
30-second watchdog to the RM prepare-only probe. The probe built with
`-Wall -Wextra -Werror` and passed its self-test. A fixture ran the same
watchdog with a one-second limit and verified exit status 124 without
opening GPU devices. The integrated driver at `09d2ec6f` built for Linux
7.0.0-44-generic and passed the static gate. The unchanged Rust test
sources passed 1286 tests, with 150 ignored. The USERD C fixture also
passed after the final merge.

## Cold-start VFIO comparison and model control

P100 and P104 were tested separately in four VFIO guests using the same
QEMU topology and kernel for each card. The NVIDIA control used 580.178.04.
The nvdriver comparison used diagnostic source `e3e9d5c0`.

| Card | NVIDIA control | nvdriver comparison |
| --- | --- | --- |
| Tesla P100 PCIe 16 GB | POST advanced from 0 to 2. CSTATUS advanced from 0 to 0x209. CUDA context, allocation, memset and 4096-byte readback passed. | POST and CSTATUS stayed at 0. No BAR1 USERD mapping was established. GPFIFO allocation returned RM status 0x56, and CUDA context creation returned 801. |
| P104-100 8 GB | POST advanced from 0 to 2. CSTATUS advanced from 0 to 0x208. The same CUDA and readback checks passed. | The scratch preflight stopped before WPR when it read zero capacity. This run did not exercise the separate signed DEVINIT diagnostic. |

After restoring NVIDIA, each card independently generated eight tokens
from the same Stories15M Q4_0 GGUF with llama.cpp b12359. Both produced
identical output and offloaded all seven layers. The first prompt
evaluation took 24.4 s on P100 and 15.6 s on P104. A repeat gave
122 ms and 110 ms. The acceptance script allows 50 s for completion and
requires the expected PCI device, verified CUDA readback and cleanup,
a nonzero final CUDA model allocation and 7/7 layer offload.

## Validation of the updated source

The source commit `b9ecb8f5` has the same Git tree as the tested local
revision `d71b3799`. Its base is upstream `6a8a0bc`. The update adds GP100
ROM parsing and a test-transport DEVINIT sequence, opt-in P104 VFIO
diagnostics and a guest CUDA and model acceptance check.

The test run passed 1,323 Rust tests with 151 ignored, seven standalone
GP100 parser and sequence tests, and five acceptance tests including both
NVIDIA stock model captures. The matching P104 ROM fixture passed on the
prior integrated revision. The module built for Linux 7.0.0-44-generic
and passed the static gate. IBT was disabled in that kernel configuration.
The module SHA-256 was
`9e7c690d62ec9cbfc19562772f5796acc13ba14583c57d34b4d1119fb6c246cf`.
The module extracted from each prepared P104 guest archive matched it.

The P104 signed DEVINIT attempt and CUDA context creation on nvdriver
remain open hardware checks, along with nvdriver model inference on both
cards. Both cards were restored to NVIDIA after the comparison.

## Ownership checks and runtime guest acceptance

Source `94dea8b0` preserves the tested tree at `735aab79`.

- GP100 Falcon PIO was replayed against the full ROM from the test card
  through a simulated transport. The test covers the DWORD-rounded
  DEVINIT tables and scripts, both PMU resets, the DEVINIT wait and
  PRE_OS submission. Twelve parser and transport tests passed.
- The GP104 mock PCI fixture passed 672 checks for retaining the same
  owner across DEVINIT and preventing runtime admission after a failed
  write or unverified readback. The normal probe does not yet invoke it.
- A UVM system-memory page-list map now reports an unacknowledged
  invalidate or BAR0 loss to its caller. If page tables may already
  reference backing memory, the driver keeps that backing and withholds
  the GPU virtual address. Other mapping paths remain outside this
  change.
- The runtime guest records CUDA context and memory checks plus
  text generation in one serial result. Both guest profiles booted
  without PCI passthrough and reported the missing device. The host
  checker rejected both even though QEMU exited successfully. Ten
  runtime and serial tests passed, including replay of both stock
  model captures.

The native source at `b00f97fe` passed 1,323 Rust tests with 151 ignored.
The module and UVM bridge built for 7.0.0-44-generic. The bridge matched
all 77 checked symbol CRCs for NVIDIA 580.178.04. The main module SHA-256
was `2294d20a6d0f34ba13c4d3247e2a757d66b7970fbe8526e92412c1f7f424b72d`.
The guest tooling added above does not change module sources.

Physical POST, CUDA context creation and model inference with this
nvdriver build remain to be tested on both Pascal cards.

## Dedicated Pascal guest checks and GP104 ACR gate

Source `f004e7c` preserves the tested tree at `9badad6`. The branch
retains upstream base `6a8a0bc` and excludes PR #395.

- The P100 guest inspector takes two read-only BAR0 snapshots and
  validates the full live PROM against the board hash before accepting
  the cold-state sample. A QEMU boot without passthrough refused the
  missing device. A fixture cannot serve as live ROM evidence.
- The P104 same-owner mode retains the PCI lease through DEVINIT.
  Its guest verdict recognizes only a fresh POST-only completion
  with CSTATUS 0x208 and Bus Master clear. It requires the runtime to
  remain blocked. An actual KVM guest without passthrough refused
  both the missing device and simultaneous DEVINIT modes.
- The GP104 ACR acceptance tests replay the reported SEC2 completion
  and protected interval. The replay stops at retirement while WPR
  remains active. Scratch is released in the test transport only after
  verified WPR disable, instance removal, detach and restoration.
  The live probe still stops at POST.

The native source at `416237c` passed 1,332 Rust tests, with 151 ignored.
The PCI suite included 736 GP104 owner checks, and 25 P104 guest tests
passed. The main module and UVM bridge built for 7.0.0-44-generic.
The static module check passed and the bridge matched all 77 checked
NVIDIA 580.178.04 symbol CRCs. The staged P104 module SHA-256 was
`5fe327a322f1ddad3d66829600449c83c48a9b67a0ff29caedbfd314ef8f1738`.

The new guest modes still need physical testing. CUDA and local model
generation under nvdriver remain open on both Pascal cards.

The P104 POST-only launcher now checks that the target is the sole
function in its host IOMMU group. A shared-group fixture refused
before starting QEMU. The P104 guest and launcher suite passed 26 tests.

In two KVM guests with QEMU EDU in place of passthrough, the endpoint
appeared at 0000:01:00.0 in the P100 topology and 0000:03:00.0 in the
P104 topology. The P100 inspector rejected the mismatched PCI identity.
The P104 guest stopped because no NVIDIA device was present. A [lifetime
note](../GP104_VFIO_SAME_OWNER.md#failure-disposition-and-runtime-admission)
records how to retain WPR for FECS and check retirement before reclaiming it.

## GP104 firmware package and the GP100 owned attempt

The installed 10-record GP10x pack failed the archived signed SEC2 and
graphics WPR replay because it lacked the SEC2 bootstrap loader and its
metadata. The extractor now includes those two original records. It
preserves the original 10 records byte for byte and still checks the
source NVIDIA 580.178.04 object's SHA-256. A fresh extraction and
`--check` produced a 12-record, 135832-byte pack with SHA-256
`41fcdb551194ee3dfd65232737da81176fc77aa3962a4509d52b6e9b80806739`.
Both this pack and the 26-record archival pack passed the replay.
The installed firmware was left in place.

The replay accepts the signed GP104 SEC2 result and retains the WPR and
scratch reservation. It verifies FECS and GPCCS records in the saved
graphics image. A hardware transport for the private reservation and
FECS bootstrap is still pending. On GP100, the owned-attempt test pins
the board ROM, repeats preflight on the same lease and distinguishes a
confirmed POST from the measured stock capacity checkpoint, CSTATUS
0x209. Its transport remains simulated.

Source `9a8f000` matches the tested local tree at `b0fb67a`. The build
passed 1,335 Rust tests, with 152 ignored, plus the separate GP104
archival replay and the GP100 owner and PIO suites (16 and 13 tests).
The kernel module and UVM bridge checks passed. The main module SHA-256
was `3265b28db485c6858102002ffce9943450a6afe550823c35c133e7bc61cabdea`.
No physical GPU run was performed for this update.

## GP104 private ownership checkpoint

The diagnostic keeps a private GPU generation on the same BAR0 lease after
verified POST, with bus mastering disabled. The guest verifier now accepts
stage 5 only with a nonzero generation, an explicit unregistered scratch
result and a blocked runtime. Public RM/UVM lookup cannot see the private
generation. The guest image was staged for the exact module, with SHA-256
971c71ea8b7de2fc92480261f121d5f1509090fa895948dd889c43aba7dc08ab.

On Linux 7.0.0-44: 1335 Rust tests passed (152 ignored in the standard run),
14 private-registry fixture tests and 26 guest tests passed, and the archive
replay with the 12-record pack passed separately. The module static check
and the UVM bridge check passed, with 77/77 stock CRC matches. The guest
image was not booted on a physical GPU for this revision. A reservation
shared by the engine, RM and UVM allocators is still required before
starting signed SEC2 and testing FECS on this private generation.

## GP104 private scratch reservation

The opt-in reservation retains the post-DEVINIT owner and checks the
effective allocator ceiling against the scratch range derived after
stable WPR readbacks. While the generation is private, public RM, the
legacy engine and UVM allocation entry points remain fenced. The
reserve-only VFIO guest verifies the distinct stage 9 checkpoint,
including the same nonzero private generation, explicitly reserved
scratch and a blocked runtime. It also requires fresh, unique boundary
notes from the same PCI function before the checkpoint. With 8192 MiB
confirmed and an 8 MiB request, the expected range is [8136, 8144) MiB
and the allocator cap must be at most 8136 MiB. The limit accounts for
the native allocator cursor 48 MiB below the top of VRAM.

Linux 7.0.0-44: 1335 Rust tests passed (152 ignored in the standard run),
17 registry fixtures and 28 P104 guest tests passed, and the 12-record
SEC2/WPR archive replay passed separately. The module static check and the
UVM bridge check passed, with 77/77 stock CRC matches. The guest image was
staged with module SHA-256
2d5ce5fc1516767e617c9f75914bc3b41e5984b7a1d22c97432d9597f26f3575.

This revision was not run on physical hardware. The separate signed
SEC2 transport and ordinary runtime activation are still pending.

## GP104 signed SEC2 and retained WPR checkpoint

The signed-only VFIO diagnostic uses the same private GP104 PCI owner and
scratch reservation from the previous checkpoint. The guest binds firmware
lookup to its own initramfs directory and checks the exact firmware pack
and WPR input before loading the module. It requires fresh scratch and
WPR bounds before stage 11. The expected protected interval is
[0x1fcd00000, 0x1fcde0000), and PCI quiescence is rechecked after the
signed bootstrap. Stage 11 leaves the GPU private and the runtime blocked.

On Linux 7.0.0-44, 1337 Rust tests passed (152 ignored) and the signed
SEC2/WPR archive replay passed separately. All 31 P104 guest tests,
module static checks and UVM bridge checks passed, with 77/77 stock
CRC matches. A QEMU guest with no PCI passthrough verified the kernel
firmware lookup path and both pinned input digests.

The stage 11 guest was prepared with module SHA-256
9a7ca882e1d3030a980907d1f8e8ea998c6922e2bde88b70737b8aa2f69efd46.
This module has not executed signed SEC2 on the physical P104.
FECS, hardware retirement, CUDA and model inference remain unverified
for this revision. The firmware and captured WPR input are local
diagnostic artifacts.

## Combined GP100 DEVINIT and GP104 signed diagnostic module

The GP100 kernel bridge uses caller-owned parser storage, separates the
DEVINIT and PRE_OS call frames, and avoids implicit memory primitives that
generated GOT relocations in the earlier module. The unchanged static
gate passed with a largest conservative frame of 1016 bytes (limit
1024) and no GOT relocations. GP100 and the two GP104 opt-in profiles are
mutually exclusive.

The P100 guest verifies the POST bit and an independent readback of the
stock CSTATUS checkpoint 0x209. Early failures report the PCI probe or
pre-consumption stage and errno when the guest has matching fresh
evidence. The checkpoint does not verify usable VRAM or CUDA context
creation. The archived pinned PROM was used for 16 GP100 owner and
13 PIO tests. The standard Rust suite passed 1337 tests (152 ignored),
52 Pascal guest tests passed, the UVM bridge matched 77/77 stock CRCs,
and the signed GP104 archive replay separately passed.

The P100 run-once and P104 signed-only VFIO images were staged with the
same module (SHA-256
3b4479133ead76b992e83b4b8054232db7a51a8740c77973f2983b84a177aa5c).
Without passing through any physical GPU, QEMU verified the P100 guest
rejects an emulated device at the expected BDF before module load. It
also verified that all three combinations of conflicting module modes
return EINVAL and leave the module unloaded. Both new images still
require physical verification. The firmware and captured WPR input
remain local diagnostic artifacts.

## GP104 FECS live-reply diagnostic

The fecs-only guest adds a context-size query on the same private PCI
owner after signed SEC2 and retained WPR. It only issues the method when
FECS and GPCCS report running, the FECS mailbox is ready, and the graphics
front end is idle. Stage 13 requires fresh WPR and context-size evidence,
plus a quiescent PCI function. Stage 12 preserves the reservation and
reports the failing checkpoint. If a front-end register blocks the call,
the report includes its offset and observed value. The probe does not
acknowledge a pending FECS interrupt or start CUDA.

An offline comparison confirmed that the captured GP104 WPR contains a
different SEC2 image from the queue bootstrap used by upstream PR 358.
The NVIDIA path to the GP104 LSF v2 graphics bootstrap still requires
PMU readiness and registered WPR. No hardware FECS reply is claimed.

Linux 7.0.0-44: 1341 Rust tests passed (153 ignored), 53 Pascal Python
tests passed, and the two separate GP104 archive comparisons passed.
Module static checks and the UVM bridge passed with 77/77 stock CRCs.
The guest was prepared with module SHA-256
cc706ff698f4dae95c2a5283623de91d2002e3035092df4c641b8c64c0edac1f.

The module now rejects signed ACR without the same-owner target and
scratch reservation parameters, and rejects FECS without signed ACR.
The kernel returns EINVAL before selecting a driver path for those
incomplete profiles. In QEMU without PCI passthrough, four invalid
combinations returned EINVAL. A complete FECS configuration reached
the PCI check and returned ENODEV, as expected. None left the module
loaded. This configuration-guard run used module SHA-256
a3308ef0d4d6f4f8d52b0963cb31209a2f3605a13539f19fbc22e96e3f9165db.
The module static and UVM bridge checks passed again.

## GP104 PMU FBQ observation and offline protocol

The pmu-only guest observes the PMU control register, hardware
configuration and six queue cursors after signed SEC2 and verified WPR.
It requires fresh evidence for all eight registers and checks the
terminal status against their values. It reports whether the sample
matches the stock register shape while leaving the transport unconfirmed.
The PMU observation and FECS query options are mutually exclusive.

Replay of the stock 580.178.04 command path for GP104 selects LPQ
(queue 1) for WPR registration and the FECS/GPCCS bootstrap requests.
The test transport demonstrates that a successful registration reply
permits the subsequent requests. A refusal stops the sequence.
The production PMU still needs an owned RAMIN and FBQ mapping, verified
LS start arguments and a fresh INIT message. The earlier bind's RAMIN
address overlaps this candidate's protected WPR and cannot be reused.

Linux 7.0.0-44: 1344 Rust tests passed (154 ignored), 54 Pascal guest
tests passed, and the exact-archive SEC2 and PMU protocol tests passed
separately. Module static checks and the UVM bridge passed, including
77/77 stock CRCs. QEMU without GPU passthrough rejected two invalid
option combinations and reached PCI selection with the complete PMU
profile. The guest was staged with module SHA-256
77800d621919ded939844baf4d007dfd24da7f345f741c493d025e4556534d58.
No physical PMU startup, FECS response or CUDA run was measured for this
revision.

## GP104 retained PMU binding outside WPR

The pmu-bind-only guest verifies a PMU instance retained under the same
PCI owner as signed SEC2 and WPR. RAMIN and tables occupy
[0x1fcaf1000, 0x1fcaf8000), and the rounded FBQ mapping occupies
[0x1fcaf8000, 0x1fcd00000). Both are inside the private scratch and the
FBQ ends at the beginning of WPR. Stage 16 requires the fresh
instance 0x401fcaf1 and the preceding staging and readback records.
The PMU remains stopped. The missing GP104 LSF v2 start arguments and
fresh INIT still gate further use of the queue.

Linux 7.0.0-44: 1347 Rust tests passed (154 ignored), 55 Pascal guest
tests passed and the signed-archive PMU test passed separately. The
module static and UVM bridge checks passed, including 77/77 stock
CRCs. QEMU without PCI passthrough rejected three incomplete or
conflicting modes and reached PCI selection with the complete mode.
The guest was prepared with module SHA-256
e3aeb484bde8c64e229d5e1c3aabdb866489b2188a4313cc8125de80eb1bcebc.
This revision has no physical GP104 bind, INIT or CUDA result.

## GP100 private ownership after cold DEVINIT

The GP100 handoff-only path keeps the same PCI owner across cold DEVINIT
and preparation of the private KernelGpu. It maps BAR0 through the final
FBPA amount register at 0x0093c20c and requires two consistent,
non-sentinel CSTATUS and FBPA readings. The default mapping is unchanged.
The private preparation leaves runtime blocked and does not enable DMA
or PCI bus mastering. The GP104 retained PMU binding is also present in
this build.

Linux 7.0.0-44: 1350 Rust tests passed (154 ignored), 57 Pascal guest
tests passed, and the PCI and P100 DEVINIT fixture checks passed. The
kernel module static checks passed and the UVM bridge matched 77/77 stock
CRCs. In QEMU without PCI passthrough, enabling private preparation
without a target returned EINVAL; specifying an absent target returned
ENODEV. The module was not retained in either case.

The GP100 handoff and GP104 PMU-bind guests were prepared with module
SHA-256 63e777f6b392ce995c4beca6a68f6a3eb3b7794b0b592823d9841f0b7c5658cc.
Neither guest was run with a physical GPU for this revision. CUDA and
model inference remain unverified.

## GP104 primary FBQ before PMU INIT

The signed-SEC2 private path can stage and read back the primary FBQ
and its page-table backing in one retained transaction. This opt-in
checkpoint leaves the Falcon stopped. The firmware start ABI, the
second surface, fresh INIT, CUDA and model inference stay unverified.

Linux 7.0.0-44: 1351 Rust tests passed (154 ignored), the exact signed
archive test passed separately, and 34 existing guest tool tests passed.
Module static checks and the UVM bridge passed, including 77/77 stock
CRCs. A QEMU boot without PCI passthrough rejected the new option
without signed ACR and when combined with bind-only; the test also
confirmed that the module did not remain loaded. This did not exercise
FBQ writes on a physical GPU. Module SHA-256 dbaeaeec0d2a30c3951c9ef129ac436f12d62cb30ef09d1766bbbed2c64d4e4a.

## QuixiAI master synchronization, including PR 395

The merge takes master 97a67df and includes PRs 395, 402, 420 and 421.
The resolution preserves the upstream boolean TLB-invalidate result,
Pascal diagnostics, and retention of UVM backing pages if the GPU
mapping cannot be ruled out. Checked FB flush also rejects PRI sentinel
reads before testing the completion bit. NVKMS and DRM linker roots
are included alongside the Pascal entry points.

Linux 7.0.0-44: 1365 Rust tests and 34 guest tool tests passed before
the kernel-only sentinel follow-up. Six offline FB-flush cases tested
the final function with simulated MMIO reads and writes. The final module
build, static gate and UVM bridge passed, including 77/77 stock CRCs.
The final module SHA-256 was 9a9b6cbbb5138bab0ea29681d1bf1fd9d6c5ea660bfdcd5aba508e07c72bb5f1.
No physical GPU was switched for this verification.

### GP104 prepared FBQ guest verifier

The new pmu-prepare-fbq mode accepts stage 18 only with a fresh terminal
record, the expected WPR range and FBQ instance, quiet PCI, and ordered
snapshot, readback and stopped-binding notes. Invalid, stale or
out-of-order evidence fails the checkpoint. The GP100 handoff launcher
continues to work.

Fifty P100 and P104 guest tests passed. Both images were prepared using
the same upstream-synchronized module specified above. In QEMU without
physical PCI passthrough, the guest identity checks rejected an emulated
non-NVIDIA device on both card paths before a driver test. The P104
identity check was reached using a test-only initramfs that permits a
guest with no NVIDIA device. There is still no hardware result for PMU
INIT, CUDA, or inference from this run.

## GP100 pre-ACR and retained handoff cleanup

The guest now requires a fresh pre-ACR record between the POST readback
and the 16 GiB handoff result. The driver checks stable BOOT0, POST and
CSTATUS while keeping the private owner, with DMA absent and runtime
blocked. If cleanup fails after a refused checkpoint, it retains both
resource pointers. A subsequent explicit run request may retry cleanup
under the device lock without replaying the consumed DEVINIT.

Linux 7.0.0-44: 1366 Rust tests and 52 guest tests passed before the
C-only retry routing change. Five modeled cleanup cases exercised the
final C branches, and the final module and UVM bridge passed static
checks and 77/77 stock CRCs. Both guest images were prepared with
module SHA-256 43328207f7289a2ca2e1d81e14de882bdaa037cfa9f2474daedaa7742e2b6e12.
No physical card was passed through in this verification. ACR, CUDA
context creation and model inference remain separate milestones.

## Pascal USERD map reply flags

Paired ioctl records on NVIDIA 580.178.04 yielded sixteen successful
full-slot mappings each on P100 and P104. A Subdevice handle mapped a
0xc06f channel at offset zero, length 0x200, with flags 0 in and
0x03000000 out. The earlier physical P100 run on 5808555e mapped the
same range successfully but returned 0x01010000. The independent
[GP102 trace](https://github.com/QuixiAI/nvdriver/issues/424) shows the
same stock flags on 580.196.07, but a mapping failure on its nvdriver run.

For the matching driver-owned Pascal request, the reply now preserves
the normalized default flags. The GPU-file BAR1 mapping still uses its
existing write-combined policy. The targeted test covers GP100 and
GP104, including the Subdevice request and the existing owner and revocation
checks. All 1366 Rust tests passed. The kernel module static checks and
UVM bridge passed with 77/77 stock CRCs. Module SHA-256 3068d99b4f958f7d47c98271edd32cf22b5d53a277e97f3ae960e1682e80043c.
A new hardware run is required to evaluate channel creation and CUDA.

## Pascal runlist completion readback

Pascal runlist submit, wait and reuse now use checked MMIO reads.
An unreadable register, all ones, or a PRI sentinel cannot clear the
pending state. The pending buffer remains held when submit cannot verify
completion. The existing timeout and non-Pascal read path are preserved.

Seven modeled status cases covered read faults, sentinel classes, valid
idle, pending timeout and the non-Pascal path. The rebuilt module
passed the static gate and UVM bridge checks, including 77/77 stock
CRCs. Module SHA-256 72903a76ac3a3739730b9d0f02fe70a76c46a47944b700be8eef97aed4330b3d.
The earlier P100 CE2 allocation fix from 51270e6 and Pascal runlist
entries from 0ecd155 are already in this branch. This change has no
new physical GPU or CUDA result.

### Runtime verification preparation

Prepared two normal-runtime guest images using the c6fc594b module
above. Each runs the existing CUDA context and 4096-byte copy probe,
followed by a small GGUF inference check. Both images contain the same
model, SHA-256
66967fbece6dbe97886593fdbb73589584927e29119ec31f08090732d1861739.
Two TCG control boots without GPU passthrough each emitted one failure
verdict at PCI identity verification and did not report CUDA or model
success. These are negative controls. The hardware launches are staged
and have not been run with this module.

The runtime probe now records the last successful CUDA call and reports
the failed or still-awaited call when the context, copy or cleanup fails.
The success criteria are unchanged. Eleven offline runtime tests passed,
including a simulated context timeout and replay of the saved stock
completion logs for both cards. Both staged hardware images contain the
updated probe and the same c6fc594b module as above.

### Direct channel versus hardware TSG on stock Pascal

The stock ioctl captures contain successful device-parented and
explicitly TSG-parented 0xc06f allocations on both cards. An RM device
parent does not establish that the submitted hardware channel is direct.
The available PTOP, runlist status and PBDMA register snapshots do not
tie the device-parented object to the complete hardware runlist buffer.
The direct-channel implementation and CHID preempt in
[PR 411](https://github.com/QuixiAI/nvdriver/pull/411) have been exercised
on GP102. The equivalent GP100 and GP104 comparison is still pending.

For the comparison, record the CHID and instance address tied to the
same device-parented channel and the exact runlist submission. Save the
active byte range from the first entry, with its submitted entry count.
Use [the classifier](../../tools/pascal_runlist_capture_check.py) with
the raw capture and its independently recorded metadata:

    python3 tools/pascal_runlist_capture_check.py CAPTURE --entries COUNT --chid CHID --instance BYTE_ADDRESS

An explicitly TSG-parented channel from the same capture is a useful
control. The classifier checks the entire range and declines ambiguous
or truncated captures. Eight offline CLI cases passed, including a
TSG-member match, a direct match and six refusals. No kernel module
or hardware state changed for this check.

### Runtime firmware payload verification

The first staged GP104 normal-runtime image reused an older ten-record
pack from a historical control. It was never passed through to a GPU.
The updated image now contains the twelve-record pack generated by the
current extractor from NVIDIA 580.178.04. A comparison verified all ten
old payloads byte for byte and found the added SEC2 loader metadata and
image, bundle 0x011401d8 tags 0x12/0x23. The GP104 pack SHA-256 is
41fcdb551194ee3dfd65232737da81176fc77aa3962a4509d52b6e9b80806739.
The GP100 pack reproduced its earlier SHA-256 unchanged. The extractor
check passed for both packs and the staged guests contain the verified
copies. The kernel module and acceptance workload are unchanged.

The runtime image builder now checks both SEC2 loader records in the
copied GP104 firmware before preparing an image. The twelve-test
runtime suite passed. A staging attempt using the historical ten-record
pack was refused, and one using the current twelve-record pack passed.

## GP104 inactive logical GPC query

For known GP104 topology, GR_GET_TPC_MASK now reports success with a
zero mask for an inactive logical GPC. Replaying the 580.178.04 selector
0x1f with synthetic topology returned masks 0x1d and 0x17 for logical
indices 0 and 1, and success with zero for 2, 3 and UINT32_MAX.
The preserved behavior for absent topology is NOT_SUPPORTED.
GP100, GP106 and GP107 retain their previous out-of-range behavior.
This follows the GP104 discovery result discussed in
[PR 358](https://github.com/QuixiAI/nvdriver/pull/358). It does not
establish an INIT or CUDA result on P104-100.

All 1367 Rust tests passed. Module compilation, the static gate
and the UVM bridge passed with 77/77 stock CRCs. The two normal-runtime
guests were prepared with module SHA-256 3e91f5821aee5d17916443dec75576e272796119a0d25a4ac6f75c179fa35a59.
No physical GPU was switched for this verification.

## QuixiAI master synchronization through e8998a8

Both upstream merges are included. PR 427 supplies the channel-map reply
flags and GP102 ChID 0 handling. The integration keeps the GP100/GP104
owned BAR1 requirement and our default-reply regression test. PR 387
indexes UVM page-table children by directory slot. Our GP104 private
scratch admission checks remain in the integrated UVM node.

The final build passed 1371 Rust tests, including the UVM directory tests,
and the kernel static and UVM bridge gates with 77/77 stock CRCs.
Seven first-open fixtures and six table-generator fixtures passed.
The guest RMAPI C test passed compilation with warnings treated as
errors. Both normal-runtime images were prepared using module
SHA-256 a97ced7f84ab7d1f98d92b3c03e9329b67bf766ebbfe3cd0ea01793a9ce6b825. This round did not switch physical GPUs.

## GP100 firmware inventory before ACR

After stable post-DEVINIT snapshots, the private GP100 handoff now checks
the installed firmware archive under the retained PCI owner. The pinned
580.178.04 pack contains ten records. The GP100 ACR image declares a
12,288-byte decoded image and 36 bytes of metadata, with both signature
records present and the patch location in bounds. This is an inventory
check; it performs no ACR launch or DMA and keeps runtime blocked.

The kernel passed 1372 Rust tests, plus a separate test of the extracted
firmware pack. The 52 guest tests passed, alongside final module static
and UVM bridge checks with 77/77 stock CRCs. The handoff guest contains
the pinned GP100 pack and module SHA-256 99392c14de7e7377116849dc5be2297ed698001055dfd0c1f0946b4beb744602.
Staging rejected the GP104 pack in its place. An EDU-only QEMU launch
refused the wrong PCI identity before reaching device or firmware access.
No physical ACR or CUDA test was run for this checkpoint.

## QuixiAI master synchronization through d3c2897

The merge retains UVM page tables and semaphore pools after an
unconfirmed stop, and keeps GP104 scratch admission blocked while that
GPU has an active UVM page tree. A kernel-side follow-up prevents the
replayable fault handler from adding mappings to kept page trees.
The initial owner/GPU match and the subsequent page writes use the
same eligibility check.

The merged core passed 1401 Rust tests. Nine modeled routing cases
checked the final follow-up, including kept trees during file ownership
and wildcard lookups. The final module passed static verification and
77/77 stock UVM bridge CRCs. Both normal-runtime images and the GP100
handoff guest were prepared using module SHA-256 df5c729f1d0d11434b3891e6abf719e5067b35dea16f063b6fc03bb878d18150.
There was no physical CUDA run for this build.

## GP100 ACR prerequisites and halt readback

The GP100 HS ACR helper now checks all source ranges and alignment before
writing firmware, requires the signature for the selected Falcon mode,
and rejects unavailable reads and scrub or halt timeouts. Its return
value now requires a checked HALTED observation before mailbox readback.
The normal runtime caller still treats ACR as best effort, and the
private GP100 owner does not yet invoke it. A valid mailbox read alone
does not establish authenticated WPR or runtime readiness.

Eight modeled poll cases passed, covering scrub, halt, timeouts,
unavailable MMIO and the existing behavior for other chips. The kernel
module and UVM bridge passed static checks with 77/77 stock CRCs.
The normal-runtime images use module SHA-256 9fdb7c37b62b83808c2971266e45e5b976f8c22f3cd131763187cf59c753efee.
No physical GPU was switched for this verification.

## Physical VFIO retest of 3267916 on 2026-12-03

Two separate Q35/KVM guests each received one physical PCIe GPU. The
staged `nvidia_rs.ko` SHA-256 was
`9fdb7c37b62b83808c2971266e45e5b976f8c22f3cd131763187cf59c753efee`.
Both guests used NVIDIA userspace 580.178.04.

| GPU | Last successful CUDA call | First failed CUDA call | Kernel status | QEMU |
| --- | --- | --- | --- | --- |
| Tesla P100 PCIe 16 GB (GP100) | `cuDeviceGet` | `cuDevicePrimaryCtxRetain=801` | `RM_ALLOC 0xc06f=0x56` | Clean poweroff, exit 0 |
| P104-100 (GP104) | `cuDeviceGet` | `cuDevicePrimaryCtxRetain=801` | `RM_ALLOC 0xc06f=0x56` | Clean poweroff, exit 0 |

On GP100, note `4c470077=2` means the capacity probe rejected an
available CSTATUS sample. Note `4c470078=0` records that sample and
`4c470079=1` identifies the missing USERD BAR1 binding when CUDA
requested the channel. The GP100 FBPA topology read also returned
`badf3000`. The GP104 trace shows the same channel allocation failure
without the GP100-only notes, so the exact internal cause on GP104 was
not established by this run.

Both guests stopped before the CUDA copy and model inference stages.
The P104 cold stock PMU capture is a separate procedure and was not
run in this comparison. After the host reboot the stock NVIDIA driver
enumerated both GPUs again.

## GP104 capacity retry and USERD diagnostics

Normal GP104 runtime now retries the Pascal capacity HAL after ACR/FECS
when the initial result is unavailable, using the existing register owner.
The retry applies to GP100 and GP104. A failed read, zero or a PRI
sentinel still cannot enable USERD BAR1, and the 256 MiB admission
threshold still applies after VRAM clamping. The runtime logs distinguish
skipped USERD setup (`4c470077` plus early CSTATUS `4c470078` when read),
late CSTATUS (`4c47007c`), setup failure (`4c470074`) and a missing or
unusable binding at channel allocation (`4c470079`). The late sample
uses a distinct marker from the USERD BAR1 readback flag `4c47007a`.

On Next, 1,401 core tests passed, 155 were ignored and none failed.
The module static check and UVM bridge checks passed, with 77/77 exact
stock CRC matches. Staged both VFIO guest plans with module SHA-256
`ee2fca8732ea2f5708c38d69a1efc147bcacf207a0cdaac99dd93f311c4f3eb8`.
No physical boots were performed with this module.

## P104 isolated retest with upstream PR 432

One P104-100 was passed through to Q35/KVM. The guest used NVIDIA
580.178.04 userspace and module SHA-256
`27ffb80bd6b4d695856db67d945347e6776a764b625f8bc048cd35609329302d`,
built from our `cf5d8c9` plus upstream PR #432 at `4d2d406`.
All five tests selected by the `gp102` filter, the module static check,
and the UVM bridge check (77/77 stock CRCs) passed.

- Early CSTATUS (`4c470078`) and late CSTATUS (`4c47007c`) both
  read zero. Capacity validation rejected the observed value
  (`4c470077=2`).
- At channel allocation, the runtime reported a missing BAR1 USERD
  binding (`4c470079=1`). RM returned `0xc06f=0x56`. CUDA reached
  `cuDeviceGet` and returned `801` at `cuDevicePrimaryCtxRetain`.
- The guest did not reach `0xc0b5`, the CUDA copy or model inference.
  A prior stock P104 trace contains 16 successful `0xc0b5` allocations
  and a verified 4096-byte CUDA copy. This is a separate baseline.
- QEMU powered off cleanly with exit 0. The host rebooted and both
  GPUs were visible again under NVIDIA 580.178.04.

The PR's class exposure will be testable on P104 once the channel
allocation succeeds. This run used the PR as an isolated trial.

## Cold P104 stock MMIO baseline

A physical P104-100 was assigned to a single-vCPU Q35/KVM guest with
NVIDIA 580.178.04. Stock modules loaded while trace capture was active.
The guest passed CUDA context creation and verified a 4096-byte copy.
POST and CSTATUS were both zero before module load and again before
the CUDA workload. After the workload they were `2` and `0x208`.
The guest trace reported zero overruns or dropped events. The framed
gzip was 6,421,147 bytes, and its SHA-256 verified as
`e9282fb5c70cd77609d235b6cc4bccdb246873f0c52a081360636ad3c21ee379`.

In one trace time base, the first observed nonzero POST read was
`2` at 5.960072 s, followed by CSTATUS `0x208` at 5.961946 s.
This followed an early PMU launch with BOOTVEC `0x10000` and preceded
the SEC2 BOOTVEC `0xfd00` at 8.780211 s. The later PMU launch
programmed DMEM control `0x0100ffd0` and BOOTVEC `0x5e00` at
8.822273 s. The trace shows CPU-visible DMEM accesses and FBQ
cursor movement. Firmware-internal accesses and DMA payloads were
outside the measurement.

The stock trace's only `VPR_INFO` selector-2 read returned `0x22`
at 7.911447 s, after the first valid capacity sample. The lock bit
used by PR #433 was clear at that observation. The capture cannot
establish its earlier state or the state under nvdriver.

The P104 was detached from VFIO and reattached to stock NVIDIA
in place. Both GPUs enumerated under NVIDIA 580.178.04 with the
original host boot ID.

### Early P104 PMU sequence in the stock trace

The first PMU bootstrap used before POST is distinct from the later
PMU runtime entry at BOOTVEC `0x5e00`. In the early window, stock
toggles the PMU reset at `0x10a3c0`, initializes the transfer indices,
and writes 21 32-bit words through the DMEM data port after
selecting `0x01000000`. It writes 128 32-bit words through the IMEM
data port after selecting `0x0100fe00`, with tags `0x100` and
`0x101`. It then writes BOOTVEC `0x10000` and CPUCTL `0x12`.
The next observed HALTED state precedes POST `2` and CSTATUS
`0x208`. The latter samples precede the SEC2 ACR launch.

The two captured little-endian port streams are 84 bytes (DMEM)
and 512 bytes (IMEM). Neither complete stream occurs verbatim in
the saved board PROM, the current GP10x pack, or the pinned stock
`nvidia.ko`. This comparison establishes no firmware identity:
it does not account for decoded data or values initialized at
runtime. The existing private GP104 DEVINIT uses a board-ROM plan
and a mailbox predicate. Its exact correspondence with the stock
early PMU stage must be established before changing the normal
runtime path. Captured payload bytes and live addresses are not
included in this report.

## Physical GP104 board-ROM DEVINIT under the same owner

The P104-only Q35/KVM guest used `stage-only` on `1c7e77c`, with
module SHA-256
`ee2fca8732ea2f5708c38d69a1efc147bcacf207a0cdaac99dd93f311c4f3eb8`.
The physical card began at `POST=0`, `CSTATUS=0`. The board-ROM
PIO path completed all 17 phases. The stage-5 sample returned
`POST=2`, `CSTATUS=0x208`, mailbox `0x40007007` and private
generation 1, with the PCI quiet check satisfied. The guest verifier
reported `P104_SAME_OWNER_RESULT stage-only private-owner` and
the guest shut down with exit 0.

The confirmed board-ROM PIO path reaches the same observed POST and
capacity values as the earlier stock sequence, despite the different
early PMU loading method. This checkpoint ends before scratch
reservation, signed ACR, BAR1 USERD and CUDA. The P104 was restored
to stock NVIDIA in place and the host boot ID did not change.
The next `pmu-prepare-fbq` image was staged only, using the
observed 8 GiB capacity and the pinned GP10x and WPR inputs.

## P104 signed ACR refusal and P100 ROM check

In the first physical signed-only P104 guest the private reservation
passed for [8136, 8144) MiB, but ACR returned `-EINVAL`. A repeat
with the diagnostic notes below identified production SEC2 image
preparation (`4c4703d0=5`, `4c4703d2=0`, `4c4703d1=0xffffffea`)
before VRAM staging, `stage=10`, `acr=not-started`. The stage
now survives POST revalidation, and the next note distinguishes
table composition from image preparation.

The P100 handoff image built from `e3b5fc3` stopped before PMU
writes (`consumed=0`), at the complete PROM digest check. A
read-only stock capture after restoring NVIDIA reproduced the same
digest as the guest. The current and archived PROM data differ
at 1,412 bytes in the trailing mapped aperture, from `0x38a80`
through `0x3b780`. Both declared PCI ROM images, which end at
`0x1fc00`, are byte-identical. The terminal owner path was
therefore not reached on hardware. The existing full-aperture
digest remains the admission gate for this run.

Both boards returned to NVIDIA 580.178.04 without a host reboot.

### SEC2 buffer fix and post-ACR handoff

The production preparation regression reproduced the failure with a
`0x4300`-byte CPU image buffer. The decoder uses another `0x300`
bytes for temporary signature and metadata handling. Increasing
the CPU allocation to `0x4600` keeps the staged VRAM image at
`0x4300`. The real-pack test covers both fuse paths.

The physical `signed-only` retry on module SHA-256
`aa13ef2e6bfaadbd807cf2197dbce81d80847508940fd03e19a7903cb7fa14ee`
passed stage 11. The verifier confirmed WPR1
`[0x1fcd00000, 0x1fcde0000)`. In the next PMU-preparation run,
the old POST gate rejected a zero mailbox after SEC2, although
POST and CSTATUS were still valid. The new post-ACR check retains
PCI quiet, POST and the exact capacity and leaves the original
DEVINIT mailbox as separate historical evidence. The owner
fixture passed 798 checks, including invalid capacity, missing
PCI quiescence and the original DEVINIT mailbox requirement.

A further physical retry reached the stopped-PMU admission gate
(`stage=17`, `rc=-16`, WPR retained). No FBQ snapshot or bind
was confirmed. On a refusal, the new read-only notes
`4c4703e0` through `4c4703e7` report the PMU status and admission
registers. Both GPUs returned to NVIDIA 580.178.04 in place.

### Physical PMU admission registers

The instrumented `pmu-prepare-fbq` retry used module SHA-256
`620dcb8058614bafe57a906cfbea06b94dcf713042c3359a161afb71812a1cae`.
It reproduced `stage=17`, `rc=-16` after WPR was held. On that
run the unbound PMU registers `0x10a050/0x10a054/0x10a480` and
IRQ status `0x10a008` were zero. IDLESTATE was zero, DMACTL
read `0x1`, and CPUCTL read `0x50`. The current admission
accepts only CPUCTL `0x10` or `0x20`, so it refused before any
FBQ staging. The cold stock trace had also recorded `0x50`
before its later PMU start. This is a comparison point for the
next reset/stop proof. It does not establish that the current
driver can safely start the PMU with those values.

### GP104 retained PMU context and FBQ preparation

On the isolated P104 VFIO run, driver commit `471a92f` reached
`stage=18` with `P104_SAME_OWNER_RESULT pmu-prepare-fbq retained-fbq`.
The new path accepts the observed idle, unbound `HALTED | ALIAS_EN`
state only when the reset control is ready. It requires the reset
assert and release readbacks, completed DMA scrub, and plain HALTED
before flushing and setting the PMU instance. The run read back
instance `0x401fcaf1`, with POST `0x2`, CSTATUS `0x208`, PCI
quiescence and the authenticated WPR retained.

The test deliberately ended before firmware start or CUDA. The logged
`rc=-95` is the diagnostic stage-18 stop, corroborated by the
`retained-fbq` result and guest exit 0. No CUDA context, transfer, or
inference is reported. The host reopened both GPUs under NVIDIA
580.178.04 without reboot.

The tested module SHA-256 was
`534ff55c233ce68e2c8fa89468dda6539d2bee2670eefc22eedfb4f45d7e1808`.
The serial log SHA-256 was
`bc49449acc530109bdaf96ace1eff9e9cabd88337ca59c56fe503adf3398bf61`.
The module static check and UVM bridge checks passed, including all
77 reference CRC matches against NVIDIA 580.178.04.

### Physical GP100 DEVINIT and private handoff gate

Two captures of the same GP100 board PROM differed in 1,412 bytes
between offsets `0x38a80` and `0x3b780`. The two declared PCIR
images and all DEVINIT inputs through exclusive end `0x2d46c`
matched. The driver now checks the declared image chain and the
full parser source span separately. Both raw reads within each
attempt must still match. The parser sees only the authenticated
prefix. Tests compare the decoded plans from both captures and
reject altered bytes inside the authenticated range.

On the exact `67e8e04` module, physical GP100 accepted the authenticated
ROM and executed phases 0 through 9. Two in-run snapshots reached
POST `0x2` and the stock CSTATUS checkpoint `0x209`. The final
kernel line recorded `error=0 state=5 io=0 memory_ready=0`. The
ABI reported `-EUCLEAN` before the private FBPA handoff was called
because the guard consumed the as-yet-unset memory-ready result.
The guest summary described the checkpoint as unconfirmed despite
the matching kernel readbacks. No VRAM ownership or CUDA operation
was demonstrated. The host reopened both GPUs under NVIDIA
580.178.04 without reboot.

The tested module SHA-256 was
`0dd872ad4030c23d60dd524529a27ae5a6071927d99002e78e013f1cbf0be4b2`.
The serial log SHA-256 was
`ade9b2f11b067890e21d2d3ff56bfeb6c8492c5dba0be53ab8d257adec1752b7`.
The GP100 source build passed its module static check, 18 focused
Rust tests, 24 Python tests, and all 1,384 nv-rs-core tests
with 155 ignored.

### GP100 private pre-ACR handoff on physical hardware

The isolated `533cc6b` run passed `handoff-only private-prepared`
with guest exit 0. The completed DEVINIT checkpoint now permits
the separate private handoff. Its two FBPA snapshots agreed with
the CSTATUS decoder on 17,179,869,184 bytes (16 GiB).
The kernel then logged POST `0x2`, CSTATUS `0x209`, and no DMA.
The pre-ACR firmware checkpoint returned 10 records, a 12,288-byte
image, 36 metadata bytes and signature mask `0x3`.

The test intentionally left runtime blocked. It did not start ACR,
create a CUDA context, transfer CUDA data, or run inference. The
host reopened both GPUs under NVIDIA 580.178.04 without reboot.

The tested module SHA-256 was
`96289955fe8f4aa7ddae83fee6dbfba733349412c42e17adafe8c005319ffa24`.
The serial log SHA-256 was
`7b505e2aef012c02ce82c20ad48b9a66043d15b94b35aa47dc7c05bc9eb2f85f`.
The module passed static verification. The host regression fixture
passed ten admission checks and the guest harness passed 16 tests.

### GP104 PMU state across the bind's local reset

Physical P104 VFIO on `4c57162` passed stage 18 again. Each register
sample had validity mask `0x3f`. Values are in hexadecimal.

| Point | CPUCTL | SCTL | BOOTVEC | DMACTL | ENGINE_RESET | INSTANCE |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| After same-owner ACR, before local reset | 50 | 7021 | 5e00 | 1 | 0 | 0 |
| After reset and scrub | 10 | 3000 | 0 | 1 | 0 | 0 |
| After stopped context bind | 10 | 3000 | 0 | 1 | 0 | 401fcaf1 |

The private reset cleared the ACR-provided entry vector and changed
the PMU security state. The subsequent bind did not restore either
register. WPR, POST `0x2`, and CSTATUS `0x208` remained valid. This
trace does not identify the contents of IMEM. It establishes why no
PMU START was attempted with the post-reset state.

The stock 580.178.04 INIT payload replay passed with command heap
offset zero and size `0x800`. This was a fixture test. The physical
guest did not launch PMU firmware or receive INIT. It exited normally
and both GPUs returned to NVIDIA 580.178.04 without reboot.

The tested module SHA-256 was
`8331ef42d404607af7ad3b342eec3bfa17f7e98dd314a6c8ab3b75a77dd05a24`.
The serial log SHA-256 was
`c3b2d4bcd90fbcc4d1bca1072bb55e8a3013f62d84a3389fcd7676ee94cfbb55`.
The module static check and UVM bridge passed on the integrated
revision, including all 77 reference CRCs. The isolated observer
source passed 59 focused and 1,391 total core library tests.

### Physical GP100 private signed ACR attempt

The physical P100 used the signed-only guest harness from
`15afc51` and the isolated driver module from `1823118`.
The private handoff again confirmed 16 GiB, POST `0x2` and CSTATUS
`0x209`. The new ACR checkpoint then reached the checked firmware
signature selector and returned `-EIO` at note `4c470390=0x103`.
The stage's only `-EIO` operation is the checked read of the PMU
Falcon signature-mode register at BAR0 `0x10b008`. The raw value
was not logged. The other sampled values were CPUCTL `0x20`,
DMACTL `0x80`, mailbox0 `0x300`, mailbox1 `0x0`, and WPR1 selector
words `0x1ffffe02/0x3`.

The diagnostic stopped before Falcon memory upload, START or HALT
polling. This is a distinct failure from a timeout waiting for HALT
on the older warm path. No new GP100 WPR establishment or CUDA
operation was observed. Both GPUs returned to NVIDIA 580.178.04
without a host reboot.

The tested module SHA-256 was
`28de549a39fff1489cb32f9dc183a7d9dc1f313fa035e43556582cf5ba45b119`.
The serial log SHA-256 was
`81b043b629db56b40c1282731a22d1bad4146587e6596a2106a96636edc4aecf`.
The module static check passed. The signed-only guest harness passed
19 P100 tests and the common staging path passed 37 P104 tests.

### Physical GP104 stopped PMU bind without reset

The isolated P104 VFIO run on `07db5ac` used `pmu-preserve-acr`.
It passed the same-owner signed SEC2 and private WPR prerequisites.
The `Admitted` and `NoLocalReset` samples both had validity mask
`0x3f`. CPUCTL `0x50`, SCTL `0x7021`, BOOTVEC `0x5e00`, DMACTL
`0x1`, reset control zero and instance zero all matched at these
two points.

The next low-level operation stopped inside the bind handshake,
reported as `4c4703b3=4` (Bind), `4c4703b4=0x40` and terminal
`stage=19 rc=-5`. The stage-20 success and final bound sample
were absent. These observations locate the failure within bind.
They do not identify which handshake assertion returned status
`0x40`. The guest did not start or acknowledge PMU INIT. Both GPUs
reattached to NVIDIA 580.178.04 without a host reboot.

The tested module SHA-256 was
`1a91f06168b4610a50cba0c58e789c3cc2805783cd42245e0610c1ab96d9ab34`.
The serial log SHA-256 was
`437b7c721b90c1ac73679d498905350a388e87bd29e3064bf11c857bf6c7077c`.
The integrated module static check and all 77 stock UVM CRC
matches passed. The two guest suites passed 38 P104 and 19 P100 tests.

### Physical P104 FECS method 0x21 A/B on the alternate GR path

This warm-host comparison uses the older PR #358-derived test branch.
Stock NVIDIA 580.178.04 created a
CUDA context and verified a 4096-byte copy on the P104 before each
switch. The two test modules differ only in the argument passed to
FECS method `0x21` on this P104. The common observation patch is
based on `fd34204a` and the candidate patch follows the control.

| Variant | Tested source | Method 0x21 input | Replies to 0x10 / 0x16 / 0x25 / 0x1a | First GR_ACTIVITY after GO_IDLE | CUDA |
| --- | --- | ---: | --- | ---: | --- |
| Control | `831f3038` | `0x7fffffff` | `0xd5800 / 0xa0800 / 0x3500 / 0xcf600` | `0x03200021` | `cuInit=100` |
| Candidate | `ad443631` | `0x3fffffff` | `0xd5800 / 0xa0800 / 0x3500 / 0xcf600` | `0x03200021` | `cuInit=100` |

Both variants timed out at the first GO_IDLE in both kernel attempts.
The stock argument alone did not change the FECS responses or this
failure. The earlier stock trace on the same board returned
`0x6c100 / 0xa0800 / 0x3600 / 0xcf600` and read zero activity after
GO_IDLE. In each variant both direct binds passed the corresponding
teardown checks. Stock ownership was restored without reboot.

Module static checks passed on both test binaries. Module SHA-256:
control `0abfc9a2f9e7e6e63e8c7f8cc01b48c1bc187f6d1ebf9b00f008bcb62c3c5020`,
candidate `fde5c60cf0f911c3ba017497f02d8d97c25fb3c0699a6107e87451f17df1f86d`.
Kernel log SHA-256:
control `c37691f6c8a573fe826f7270fb57815daff96a325c2d24ad2ec03a97ef9919f6`,
candidate `87863be883a76bdc4d19caa7ee7e55d99b8cfb47d4c08041a44cad220c03bb73`.

### Physical GP104 stock PMU handshake through the instance write

The P104 VFIO run on `168bcb9` preserved CPUCTL `0x50`, SCTL
`0x7021`, BOOTVEC `0x5e00`, and the protected WPR. The first
refusal was `StockAfterInstance` (substage 11), with local status
`0x40` and terminal stage 19/errno `-5`.

The module wrote INSTANCE `0x401fcaf1` and read `0xc01fcaf1` back,
a difference of bit 31. IRQ status was `0x8`. BIND_DONE read zero
and BIND_STATE read `0x008ed03d`, the same phase-5 value observed
before ACK on stock 580.178.04. The request contained the expected
`0x401fcaf1` and the attached register was zero. The owner and
security state still matched. The stricter readback check rejected
the changed INSTANCE word before ACK. A final instance and
completion readback are still required.

Module static verification and all 77 UVM CRC matches passed on the
integrated source. The guest suite passed 39 tests. The isolated
source passed 1,402 core library tests. Both boards returned to
NVIDIA 580.178.04 without reboot.

Module SHA-256 `113175599a240f42a4a0e72f0985319622c4c865862bb84fb560f21b52ca2c3a`.
Serial SHA-256 `dac725aca8b7d6dab18026b6beacb2021347a412dbd1cc1826873c5995f27480`.

### Physical GP100 signature selector

The same-owner GP100 guest used the read-only `signature-only`
checkpoint after the private 16 GiB handoff. Both samples returned
`0x00000002` from PMU DEBUG at BAR0 `0x10ac08`. The debug bit was
clear, which selects the production signature (record `0x3d`).
PMC_ENABLE was `0x02002121`, CPUCTL `0x20`, and DMACTL `0x80`.
This mode performed zero ACR firmware writes and returned
`signature-only selector-verified` with guest exit zero.

The address follows the GP100 PMU backend in Nouveau v6.8 and
matches nvdriver's existing checked firmware-signature reader.
This physical result supplies the selector evidence at the
stage where the earlier signed-only probe returned `-EIO`.
The actual ACR load and new WPR are separate checkpoints.

The tested module came from `b6c14fb`, SHA-256
`d3910a05a8ae88ca51cef73ae658538f005335ceae66ab5c55e550290112b130`.
The serial log SHA-256 was
`0193f77c87127e3d66ec94f569ea7e0d61de5767d54fb25a7b41913ebc81ac3b`.
The module passed static verification. Staging and verdict tests
passed 20 P100 and 39 P104 cases. Both cards returned to NVIDIA
580.178.04 without reboot.

### Physical GP104 pending-instance admission retry

The `34f585a` module allowed the owned INSTANCE with bit 31 set
only alongside the complete stock-shaped phase-5 tuple. The P104
still returned substage 11/status `0x40` immediately after INSTANCE.
The later failure snapshot read pending INSTANCE `0xc01fcaf1`,
request `0x401fcaf1`, attached zero, IRQ `0x8`, BIND_DONE zero
and BIND_STATE `0x008ed03d`. Protected PMU state stayed the same.

This snapshot was acquired after the predicate failed. It cannot
establish which values were visible during that predicate. The next
test separates immediate instance ownership from a bounded wait for
the request and phase-5 handshake before ACK. The current guest
stopped before ACK, and both cards returned to NVIDIA 580.178.04
without a host reboot.

The isolated source passed 1,405 core library tests and module
static checks. Module SHA-256:
`bb6ce55a7c647cee8633c822cab75f1cae679ab4847dad72e254958ddac142e7`.
Serial SHA-256:
`e0179100567d7b376ba17c4c4d103d2dd2bd35ddfb82a5b9d93931701af1ea5d`.

### Physical GP100 ACR retry with the verified signature selector

With driver source `5f375697`, P100 again passed the private 16 GiB
handoff. The signature selector correction moved the failure from
signature selection to substage `0x107`, waiting for Falcon HALTED
after the firmware upload and START MMIO writes. The result was
`-ETIMEDOUT`. The final registers were CPUCTL `0x20`, DMACTL
`0x80`, mailbox0 `0x300`, mailbox1 zero, and WPR1 selectors
`0x1ffffe02/0x3`. These match the values recorded before firmware
upload on the earlier attempt. Firmware execution and new WPR
ownership remain unconfirmed.

The isolated module passed static verification. Its SHA-256 was
`40379e75dc1504f7bf4559c80a674cb69e5c6e114c781d20c4d6cc7738a161e3`.
Serial SHA-256
`47cbc4c8b96bf5c73e45989580a55ead82d0eb8042cef6300ccc148d09707cf5`.

### Physical GP104 wait for a coherent PMU bind request

With driver source `8b24abd`, the stopped PMU test passed the prior
substage-11 guard and reached `StockBeforeAck` (13), returning
status `0x40` and terminal stage 19/errno `-5`. The later snapshot
reported BIND_DONE zero, BIND_STATE `0x008ed03d`, pending INSTANCE
`0xc01fcaf1`, owned request `0x401fcaf1`, no attachment, and IRQ
`0x8`. IDLESTATE was `1`. The protected tuple still matched. The
substage marks the validation immediately before ACK. The values
from the failing reads were not captured in that build.

The isolated source passed 1,406 core library tests and module
static checks. Module SHA-256
`0f4efd9e2db5b1e9bcb6d7fa6fd9423a8008faa4726d05064dd12c6914351e5f`.
Serial SHA-256
`75e80089c4ac8981e47f1be946db9a6e9f66f337df8ac21bcceaa40da308abbd`.
After each isolated VFIO run, both cards returned to NVIDIA
580.178.04 without a host reboot.

### Cold P100 reference with NVIDIA 580.178.04

A physical P100 passed CUDA primary context creation and exact verification
of a 4,096-byte device-to-host transfer in a one-vCPU Q35 VFIO guest.
POST and CSTATUS were both zero immediately before module load and
immediately before CUDA. After CUDA they were `0x2` and `0x209`.
The first run timed out during serial trace export. A second cold run
completed using a private guest export directory and recorded zero trace
drops, overruns or commit overruns.

The stock trace shows two PMU launches with BOOTVEC `0x10000`,
CPUCTL `0x10 -> 0x12`, and identical 128-word IMEM uploads at
IMEMC `0x0100be00`. The two 21-word DMEM uploads differ. The first
launch reached HALTED before POST became `0x2`. The second reached
`0x50` with both mailboxes zero before CSTATUS became `0x209`.
A later launch used a 12-word DMEM upload and BOOTVEC `0x5e00`
with no intervening host IMEM upload. These are stock observations.
The tested nvdriver P100 path still timed out waiting for Falcon HALTED.

Compressed trace SHA-256:
`ffb7dc03ab974d54de3a997a9bcb7a2a461886b6cb080daad6448986945d24d3`.

### Physical P104 reads at the pre-ACK refusal

The isolated `54bcf801` build captured the failing reads in the
pre-ACK guard itself. Predicate 3 failed on field 4 (IDLESTATE).
Attempted and valid masks were each `0x0f`. CPUCTL was `0x50`,
SCTL `0x7021`, BOOTVEC `0x5e00`, and IDLESTATE `0x81`.
A later sample showed IDLESTATE `0x1`. The run stopped before ACK,
PMU start, or CUDA. This establishes which read caused the refusal.
The effect of accepting that transient remains to be tested.

Module SHA-256:
`260dd21f8899cf0bd7ed48ad04feefcf15f931eed4337d7407b1f66e13724b6d`.
Serial SHA-256:
`9c2d671ad52a8c2d5f0ad08c353c3a0524f8cae360ff35c9ad8033448f2a2469`.

Both physical cards returned to NVIDIA 580.178.04 without a host reboot.
Neither result establishes model inference under nvdriver.

### Physical P104 phase-5 IDLESTATE retry

The isolated `01c40da` change accepts the measured `0x81` only
when the same validation proves the fresh phase-5 state, the
matching pending instance and request, the context IRQ, and
that no context is yet attached or complete.

On the same physical P104, `pmu-prepare-fbq` completed the
reset-based bind and reached retained FBQ (stage 18, phase 17).
This mode exercises the reset path, not the phase-5 preserve path. The guest reported `retained-fbq` and
exited zero. The retained-stop path left WPR held, with POST
`0x2`, CSTATUS `0x208`, and mailbox `0x40007007`. PMU
initialization remained unconfirmed and the driver reported
runtime blocked. This run did not attempt CUDA. Both cards
returned to NVIDIA 580.178.04 without a host reboot.

Module SHA-256:
`c389406e7610a3096712a75e183d083d46f3979c96edf39716ef943ffdef155d`.
Serial SHA-256:
`77b002522658c49fb593239e8e4bd1e923e9807702a7bee0a3502180f603df16`.

### Physical P104 reset-free bind on upstream 76ca4ab

Merge `1414d734` includes upstream `76ca4ab` and the phase-5 fix.
The matching `pmu-preserve-acr` mode passed on the physical P104:
the guest reported `retained-stopped-fbq` and exited zero.
The passive checkpoint reports point 3 (no local reset) and
the final stopped bind at point 4. CPUCTL, SCTL, BOOTVEC, and
DMACTL stayed at `0x50 / 0x7021 / 0x5e00 / 1`. INSTANCE
changed from zero to `0x401fcaf1`. The driver reached stage 20,
phase 17 with WPR held, POST `0x2`, CSTATUS `0x208`, and
mailbox `0x40007007`. Success of this mode proves the stopped
bind on this sample. It does not show whether the successful
pre-ACK read had IDLESTATE `0x81`; the receipt only records
a refusal. PMU INIT, CUDA, and inference remain unverified.

The first integrated build invocation lacked the pinned Rust
toolchain in PATH. Only the subsequent explicit Rust 1.100.0
build is counted: 1,447 workspace tests passed with 156 ignored,
the module static check passed, and the UVM bridge matched
all 77 reference CRCs. Both GPUs returned to NVIDIA 580.178.04
without a host reboot.

Module SHA-256:
`1eaccc891b5a7d9b9e76f8b16e4db3968184351dfa1381917f4952f27219a6de`.
Serial SHA-256:
`2c984c83d18dd6ff6360b9a1c84545b94b73826249b28560b2b3e0ae222c3556`.

### P100 cold stock loader attribution

The complete 512-byte IMEM write stream for both early launches
(trace lines 106751 and 643648 mark START) matches the first
512 bytes of the SHA-256-checked and expanded firmware record
`0x114fb18`, bundle `0x11432e0`, tag `0x23`. The match is
byte-for-byte in each of four local GP100 pack copies. The record's
decoded size is 768 bytes. Its loader metadata, descriptor
`0x114fb00`, declares a 512-byte load with entry/tag `0x100`.
The compared IMEM stream SHA-256 is
`0b5433d05443e7c91363b3cd873619602b00845f1b3b0f42d67ae35dee282851`.

The same loader is launched with two distinct 84-byte
`RM_FLCN_BL_DMEM_DESC` records. The first uses DMA index 4,
nonsecure and secure code lengths `0x100/0x3900`, and data length
`0x4100`. The second uses DMA index 1 and lengths
`0x100/0x1700/0x1000`. Its lengths agree with the available
GP100 ACR HS image metadata. The first launch precedes POST
and the second precedes valid CSTATUS. The trace establishes the
common loader and descriptor structure. It does not expose the
bytes behind the DMA addresses. The main image identities still
require separate confirmation before replacing the current PIO
runner. This is a stock-trace analysis, with no new firmware
execution or CUDA result on nvdriver.

The first launch's sizes also match the board's SHA-pinned VBIOS
BIT p application 4. The 256-byte boot span and the `0x3820`
code span round to descriptor lengths `0x100` and `0x3900`.
The original data, BIT I tables and scripts total `0x4039`
bytes and round to `0x4100`. The app-1 code span yields a
different length. This validates the sizes, while the actual
DMA contents are still unobserved.

### Sync b89fb55 and EDU check

Upstream `b89fb55` merges PR #415, which adds an assertion for
`GF100_ZBC_CLEAR (0x9096)` to the guest RMAPI test. It changes no
production driver source. The merged tree's module, static gate,
and UVM bridge checks passed, including 77/77 stock CRCs.
The guest RMAPI userspace program compiled with warnings treated
as errors. The EDU fixture also needed its terminal owner header
staged and an unused UVM-map stub removed. With those corrections,
its build reached modpost but failed because the guest does not
link the hardware-only private-owner functions referenced by its
copied C adapters. The new EDU assertion has not run on this tree.

### Sync 0fe8fd1 and hwmon checks

Upstream `0fe8fd1` merges PR #444. It adds device-generic hwmon
registration and duplicate registration rejection while retaining
the PCI wrappers used on Pascal. It does not change PMU or CUDA
initialization. Merge `9c5d9d50` built with the pinned Rust compiler.
The module static check, 77/77 UVM bridge CRC comparisons, and
six existing Rust telemetry tests passed. These checks cover
compilation, ABI, and telemetry decoding. This update was not
loaded on either physical GPU.

### Physical P100 and P104 normal runtime on upstream b3d0011

The integrated `3a192f26` source includes upstream `b3d0011`
(PR #432), the typed GP100 descriptor fixture, and the EDU
build corrections. The module was built with Rust 1.100.0.
The compiled source passed 1,453 workspace tests with 156 ignored,
including the four new descriptor tests and the upstream GP102
copy-class tests. Static module checks and all 77 UVM bridge CRC
comparisons passed. QEMU EDU passed with and without strict IOMMU.
For each configuration MSI and INTx each completed 458 RMAPI assertions,
including the new ZBC assertion. The validator's two negative tests
passed after synchronizing its mutation with the exact assertion count.

Each physical GPU was tested separately in a Q35 VFIO guest,
using NVIDIA 580.178.04 userspace and the normal nvdriver runtime.
A first pair of runs stopped at the harness checksum because a
different CUDA smoke script was staged. The repeat used the
script with the expected hash. The observations below are from
the repeat.

| Physical GPU | Last successful CUDA call | First CUDA failure | RM observation | Transfer / inference |
| --- | --- | --- | --- | --- |
| Tesla P100 PCIe 16 GB | `cuDeviceGet` | `cuDevicePrimaryCtxRetain = 801` | `RM_ALLOC 0xc06f = 0x56` | Neither reached |
| P104-100 8 GB | `cuDeviceGet` | `cuDevicePrimaryCtxRetain = 801` | `RM_ALLOC 0xc06f = 0x56` | Neither reached |

The later copy-engine class handling in #432 was not exercised
by these runs. Each test returned both GPUs to NVIDIA 580.178.04.
GDM, NVIDIA persistence and Nextcloud were active afterward,
and the host boot ID did not change.

Module SHA-256:
`2f66db21f27d539d821653574732d902f12b09fc0cc135e50544f2aed78e46b4`.
P100 serial SHA-256:
`33bd6f5f1e3bd0be17815a8e6182c7398063fcf38faca6d5bd1682b7b52f516f`.
P104 serial SHA-256:
`6fd2bd817c51c806b07e591b6eba76a43442c4786ec87a68748471652f850a8d`.

### Sync d2c0116 and repeat the physical Pascal tests

Merge `7ec91bb5` includes the upstream Xavier GV11B changes
from #437 and #443. The pinned Rust build passed 1,458 workspace
tests, with 156 ignored. Static module checks and all 77 UVM
bridge CRCs passed.

The exact module was then tested on the physical P100 and P104,
one GPU per Q35 VFIO guest, with 580.178.04 userspace. Both
passed enumeration. Both returned 801 from
`cuDevicePrimaryCtxRetain` and logged `RM_ALLOC 0xc06f = 0x56`.
The late CSTATUS sample was zero (`4c47007c=0`). The capacity
receipt recorded a readable register with no accepted VRAM
size (`4c470077=2`, `4c470078=0`). The USERD lookup receipt
(`4c470079=1`) records the absent BAR1 USERD binding immediately
before the allocation refusal. The data transfer and model stages
were not reached. Both cards returned to the NVIDIA driver
without a host reboot.

Module SHA-256:
`92732727f9bd96b7ba846ed3ba872020aad7a326e3f95fb06183539a64b20181`.
P100 serial SHA-256:
`6a5258c4bf728bb26418256590ac330afa3a655a03758752f61cd107e0636f2f`.
P104 serial SHA-256:
`2ab5be32e76490ffa331f19bec2f88c905631653cd5c350cf0c86a102927d924`.

### Physical capacity checkpoints before public runtime

On the exact `7ec91bb5` module used above, the hardware isolation
probes accessed capacity through the private DEVINIT path. P100
`handoff-only` accepted live POST `2`, CSTATUS `0x209`, and
16 GiB at the pre-ACR checkpoint. The verifier observed DMA absent
and runtime blocked. P104 `stage-only` reached stage 5 with POST
`2`, CSTATUS `0x208`, and PCI quiet. These results establish a
difference in initialization state on the same module. They do
not establish how the public owner can reach or retain that state.

P100 serial SHA-256:
`4b8e1609aff128b42eedddc711decdf0d76db192aff07bccced585e8a9b0bd2d`.
P104 serial SHA-256:
`6a5edfeb32ec99e9f7aae90c3dbd8aeed2f51d507b7cb595b4067131cafd15ef`.

### Sync 41f02168 and physical repeat

Merge `0e73e27f` brings in upstream #388 (system-memory scatterlist
DMA, UC/WC mappings, and allocation lifetime tracking). In the
PCI adapter conflict the merge retains local resource ownership
bookkeeping and the upstream maximum DMA segment setup. In the
Rust link rule it adds all six upstream references and retains
the branch's checked UVM allocation entry and Pascal references.

The build passed 1,476 workspace tests with 156 ignored, module
static checks, 77/77 UVM bridge CRC comparisons, and QEMU EDU
with and without its emulated IOMMU. Both result gate tests passed.

The exact module was retested on each physical card via VFIO with
NVIDIA 580.178.04 userspace. Both passed enumeration, then logged
late CSTATUS zero, no BAR1 USERD binding and `RM_ALLOC 0xc06f = 0x56`.
Both failed context retention with CUDA 801 before a transfer
or inference. Both returned to NVIDIA 580.178.04 without host
reboot and the Nextcloud service remained active.

Module SHA-256:
`1ef776f43c0352674385345cfd8a17cb33319be8a3b1786313d962307345fab4`.
P100 serial SHA-256:
`8c9f81ba823dde7e6c314d6e70befdb28508b423258a95eea322f234e3fe4dc9`.
P104 serial SHA-256:
`3a2529e3888952194e87b457b9d7104b2b64fcb04ee101c3edcab17031203800`.

### P104 normal runtime POST samples

The exact `fc540dc9` diagnostic module reads POST for P104 at
the same two checkpoints as P100. The physical P104 VFIO run
read POST zero both before legacy initialization (`4c470380=0`)
and after it (`4c470382=0`). Neither read reported an error.
Late CSTATUS was also zero. The normal runtime reached enumeration
but did not admit BAR1 USERD, then returned CUDA 801 from primary
context retention. In the separate private stage-only test above,
P104 reached POST 2 and CSTATUS `0x208`. The two sampled public
checkpoints have no evidence of completed POST. Neither transfer nor
inference was reached. Stock NVIDIA was restored without reboot.

The diagnostic module passed the static gate and all 77 UVM bridge
CRC comparisons. Module SHA-256:
`e5d9fc584912809de9c0a299b766179242295b5fabb33839bc22b551222ecf11`.
P104 serial SHA-256:
`5b891471f46f92a98574ca82bd67745814a514200529e29797363229e5152ab2`.

### P100 ordinary runtime after a clean stock-driver release

A single Q35 VFIO guest kept the same physical P100 and PCI
function for the whole comparison. The stock 580.178.04 driver
started from POST/CSTATUS zero, passed CUDA context creation and
the exact 4,096-byte copy, then unloaded UVM and the main driver.
The card retained POST `2` and CSTATUS `0x209` after both PCI
unbind and module removal. PCI Bus Master was clear and no PCIe
transactions were pending at the handoff.

The exact `f430013a` source then entered normal nvdriver runtime.
Both POST samples were `2`. The BAR1 USERD initialization reported
its validation, invalidation and base receipts (`4c47007a=1`,
`4c47007b=0`, `4c470075=0x10000200`). The CUDA subprocess
still timed out after 55 seconds. This trial established that the
normal owner could initialize USERD on the warm GPU. Its runner
did not retain the partial CUDA call output on timeout, so the
last completed CUDA call cannot be inferred from this run.

The first version of the guest script failed to import its helper
in the stock-unbind subprocess. The run above used the corrected
script. Both runs restored NVIDIA on Next without reboot.

Module SHA-256:
`e0ba9f72e0e3e9e3533ca213cfe8c3ccbbf7d8d033aa09480e1425a194db0af4`.
Completed comparison serial SHA-256:
`4edd895011c3fb92c044ad008d2540fc57d5bc3296835e16e6fded711078212d`.

### Sync 0f8299f4 and validate both Linux bridges

The merge includes the CMP product-ID change (#450) and the DCB
and NVKMS update (#446). The Rust link rule retains the existing
Pascal and checked UVM symbols and adds the two NVKMS query
validators. Workspace tests passed (1,486 passed, 156 ignored),
the kernel module static gate passed, and the UVM and modeset
bridges matched 77/77 and 2/2 reference CRCs respectively.
The warm physical comparison above used the preceding source.

### P100 warm timeout with CUDA and ioctl capture

The warm VFIO comparison was repeated with the same `f430013a`
module. Stock again verified all 4,096 bytes and left POST
`2` and CSTATUS `0x209` after release. With normal nvdriver
and BAR1 USERD initialized, the captured application output
records `cuInit = 0` and `cuDeviceGet = 0`. The process
timed out during the next operation, context retention.

The bounded userspace hook recorded 37 address-space queries
`0xd01`, 37 mapping calls `0x4e`, and 53
`MC_SERVICE_INTERRUPTS` calls (`0x20801702`). All 18 of the last
recorded calls were the interrupt service escape and each had
transport return code zero. The hook changes the observed userspace
environment. The preceding uninstrumented run reproduced the
timeout. These observations identify the polling loop without
establishing which GPU operation was still pending.

The host returned to NVIDIA 580.178.04 without reboot.
Comparison serial SHA-256:
`b3f37cd52b7dcf84dcabede6cfc6ae7a4c54905eebb8e0aaac10670e60b81a4a`.

On P104 a separate stage-5 capacity probe completed, but the
guest could not transition from its private owner into a normal
driver load. Module removal while that owner was live returned
EAGAIN. The guest driver suppresses PCI bind/unbind attributes,
so the explicit unbind attempt stopped at the expected guard.
No runtime CUDA result was produced by that comparison.

## PR 453 review follow-up and QEMU EDU

The source tested was `8946e9a7584e6890284f1158dd330fe687c49bc8` on
Linux 7.0.0-44 with QEMU 10.2.1 and KVM. The tests used the emulated EDU
PCI device exclusively. The NVIDIA cards were outside both guests.

| Guest configuration | IRQ modes | RMAPI assertions per mode | Result |
| --- | --- | ---: | --- |
| Without virtual IOMMU | MSI, INTx | 458 | Passed |
| Intel virtual IOMMU, strict mode | MSI, INTx | 458 | Passed |

Both guests exited with status 0 and no result validation errors. The 458
assertions include the `GF100_ZBC_CLEAR` case. The four committed report and
serial fixtures are new captures. The JSON reports use repository-relative
artifact paths and record SHA-256 digests of the kernel, initramfs, and guest
module. Replaying the captures and their tampering cases passed both tests in
`tests/vm/test_result_gate.py`.

The same source passed 1,491 workspace tests with 164 ignored. Eight opt-in GP100
lifecycle tests also passed with two captured ROM fixtures before the final
default SYS mapping change. The production module's static validation and
UVM bridge CRC check passed. The EDU fixture compiled using the standalone
guest crate, which does not include the production UVM FFI module cited in
the review. No EDU stub was needed.

The review fixes also cover PCI disconnect compatibility, GP104 reservation
preflight, fixture robustness, and retention of system-memory backing and
its DMA map when translation state cannot be confirmed. In that exceptional
state, the driver prevents reactivation and may retain the module until a
verified recovery path exists. These changes were not tested on physical
Pascal GPUs. The firmware and PMU findings remain open.
