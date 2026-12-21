# Turing FP16 Tensor-Core Unlock Study (TU102, study only)

Status: **documentation and measurement plan only; no code change.** Any register
write, signed-payload execution, or boot-order change requires explicit user approval
and is not implemented here.

## Question

Can `nvdriver` offer an opt-in TU102 FP16 tensor-core speed unlock comparable to the
pre-driver community tools that unlock full-rate FP16-accumulate tensor math on
Turing?

## Short answer

Not through the normal RM-control driver interface. The community unlock is a
**pre-driver** hardware-state change performed before the GPU driver binds: it runs
NVIDIA-signed firmware through the falcon/booter flow and writes protected speed
selectors (and releases an ACR mutex). `nvdriver`'s clean-room surface (GSP-RM and
public RM controls) exposes no such control, and bundling a third-party signed
payload mechanism inside the driver would conflict with the project's clean-room and
no-bundled-payload rules. A future opt-in would need separate design review and
explicit user approval.

## What the community mechanism does (published facts)

- `[doc]` The community Linux kernel module loads from initramfs **before** any GPU
  driver can bind, takes a list of target PCI addresses (or all), skips cards that
  are already bound or powered down, and may issue a PCIe FLR first. The unlock
  normally succeeds without a card reset; a failed step may reset the card, and if
  the GPU firmware does not stop the pre-driver module, it logs an error and keeps
  its DMA buffers until power-off.
- `[doc]` Published description: two speed selectors are written (SS0 =
  `0x88888888`, SS1 = `0x8`), ACR mutex 3 is released, and control returns through
  the normal booter finalize path. The payload uses NVIDIA-signed firmware (booter
  load, TU102 SEC2/FWSEC/GSP images) with SHA-256 verification and patches data in
  DMEM using TU102 layout constants (PLM `0x00409650`, SS0 `0x00409664`, SS1
  `0x0040966c`, readout `0x00409668` recorded here as facts only, not a
  prescription).
- `[doc]` The community project's tested target is a TU102 GeForce (RTX 2080 Ti,
  `10de:1e07`) on an older driver series; its supported PCI ID table does not list
  a Quadro RTX 6000 (TU102GL `10de:1e30`). Reported effect on TU102: cuBLAS FP16->FP32
  from about 50-56 TFLOPS to roughly 68-91 TFLOPS.
- `[doc]` `nvdriver`'s own `docs/PARITY_AND_UNLOCKS.md` and `40-series-notes.md`
  describe a pre-boot initramfs unlock on an Ada-generation host using NVIDIA
  signed firmware and the same SS0/SS1 selector concept, surviving PCIe/VFIO resets
  until the next physical GPU power cycle. Whether such a host pre-boot sequence
  leaves a passthrough card in an unlocked state that changes the FP16->FP32 rate
  has not been measured.

## Why `nvdriver` cannot do this as a normal opt-in

- `[header]` No public RM control in the 580.178.04 SDK exposes tensor speed
  selectors or ACR mutex release, and there is no public NVML or NVAPI (public)
  control for them either.
- `[doc]` Turing boot flow: `nvdriver` reads the VBIOS, extracts the FWSEC image
  (code type `0xE0`), patches the RSA-3K signature by fuse version, loads and runs
  FWSEC-FRTS (carves WPR2, copies the verified VBIOS into the FRTS region), runs the
  booter (signed, from firmware) and then GSP-RM; boot preparation resets the
  GSP/SEC2 falcons and programs WPR2. The GSP falcon security (fuse-based PLM/SS
  registers) only accepts signed/authorized microcode for the protected writes.
  Raw host writes to those registers bypass the RM control surface and the
  safeguards that make a driver safe to load on many systems.
- `[inferred]` Implementing the unlock inside `nvdriver` would require one of:
  carrying and executing a third-party signed-payload mechanism (clean-room
  conflict; `nvdriver` does not bundle third-party HS-Falcon payloads), raw register
  writes to protected falcon/PLM/SS registers, or changing boot order/state in a
  way that can reset or hang the card. All require explicit user approval. On a card with
  marginal cooling and a 220 W cap, the higher tensor draw the unlock permits is
  also a real thermal risk.
- `[inferred]` A normal opt-in module parameter cannot reach these selectors
  through GSP-RM controls, so adding a placeholder parameter or a partially wired
  path would be misleading. None is added here.

## Non-nvdriver routes (documentation only)

- A user can run a pre-boot module from the host initramfs before the driver binds.
  That is outside `nvdriver` and outside this tree: it uses NVIDIA signed firmware
  from a newer release and explicitly targets selected PCI IDs. The `10de:1e30`
  gap in that list is a fact to check before any use on a Quadro RTX 6000; this project
  does not modify third-party modules.
- Windows tools use undocumented driver-level mechanisms; there is no documented
  Linux equivalent in the public RM/NVML interface. They are not reproducible in
  the clean-room VFIO Linux environment.

## Measurement plan (VFIO guest; unlock attempt requires explicit user approval)

No unlock is attempted by this study. If explicit user approval is given, measure on
a dedicated test card in a VFIO guest only, with fan 98-100 %, `-pm 1`, `-pl 220`
(220 W on the test card), abort at >= 90 C or `(GPU Slowdown Temp - 2 C)` if
lower, or on any thermal/HW slowdown event, Xid, CUDA error or hang; 83-89 C is
logged and normal.

1. Baseline under stock 580.178.04 (no unlock): raw PTX FP16->FP32 tensor MMA
   throughput and cuBLAS `4096^3` FP16->FP32 (CUDA 13 / `sm_75`), plus temperature,
   power, clocks, Xid and dmesg; record `nvidia-smi -q -d CLOCK/-d POWER/-d
   TEMPERATURE`.
2. Baseline under `nvdriver` (no unlock, same parameters): same measurements,
   confirming the driver itself neither gains nor loses tensor rate.
3. Optional, **only after separate explicit user approval**: pre-boot unlock from the host
   initramfs, then repeat the same measurements in both arms (stock and `nvdriver`),
   watching temperature/power and stopping on any limit above. Note that per the
   published behaviour the unlock does not persist past a physical GPU power cycle;
   revert = guest power cycle and stock module restore. Record exact PCI ID, firmware
   and driver versions; if the card's `1e30` ID is unsupported by the pre-boot
   module, report that result and stop.

Live status: no FP16 unlock measurement has been run in this tree. The optional
read-only baseline (steps 1-2, no unlock, no register I/O) is a pending VFIO guest
check; it does not change this study or add code.

## Acceptance

- Docs-only diff (`docs/TURING_FP16_UNLOCK_STUDY.md`), offline validation green.
- No new module parameter that writes registers, no payload extraction, no falcon
  boot changes, no dependency on third-party firmware.
- Any future unlock work requires a separate explicit user approval and design review.
