# Milestones for Targets

Issue #998 asks for a forward direction: which targets are in progress, what counts as done, and where a new
contribution fits. This page defines that. It does not replace [docs/PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md)
(per-device verification status) or [docs/PARITY_LEDGER.md](PARITY_LEDGER.md) (operation-level parity inventory);
each milestone names the evidence document that decides when it is met.

## How a milestone is defined

- One milestone per **target**, not per subsystem. A subsystem PR belongs to the milestone of the architecture it
  unblocks; a change that unblocks several targets carries the label of each.
- A milestone is **met** only with the evidence named in its exit criteria, recorded in the linked document.
  Offline oracles are `[A]`/`[D]` evidence and never close a silicon gap on their own (AGENTS.md §1.3).
- GitHub milestones carry the same names, so an issue or PR can be assigned without ambiguity.

## M1 - Pre-GSP parity blockers (Maxwell 1/2, Pascal)

**Target.** Every pre-GSP chip tuple in `src/nvidia/src/gpu/chip_arch.rs` completes a stock-equivalent bring-up
(`[O]` on physical silicon) and every open pre-GSP issue either lands a fix or documents a stock-equivalent
explanation.

**Exit criteria.** `tools/validate_all.sh` 36/36 on a quiet tree; the field reports for the enabled chips reach
`nvidia-smi` and a CUDA round trip with stock parity digests; GPU support matrix rows for Maxwell 1/2 and Pascal
show "verified", not "partial".

## M2 - Turing/Ampere GSP parity

**Target.** GSP-RM boot, unload, CUDA, UVM and hwmon on TU10x and GA10x match stock 580.178.04 byte-for-byte on
the documented workloads.

**Exit criteria.** The CUDA parity suite reports the same digests as stock with no unexplained field difference;
`docs/PARITY_AND_UNLOCKS.md` rows for Turing and Ampere lose their remaining caveats.

## M3 - Ada parity

**Target.** Ada (AD10x) keeps the RTX 4060/4090 results while the known gaps close: display class `0x73`, the
615 hwmon mirror, and the `total_mem`/`pageable_memory_access` differences named in the matrix.

**Exit criteria.** The Ada row lists no known gaps beyond hardware that was never tested, and the 615 profile
reaches the same parity as 580.

## M4 - Blackwell 2 (GB20x) bring-up

**Target.** GB202/GB203/GB205 reach GSP-RM boot, MMU format 3 mappings and a CUDA round trip (see #988, #895,
#1136, #1178).

**Exit criteria.** A GB20x field report reaches `vkCreateDevice`/CUDA without the format-2 page-table fault, and
the matrix row stops saying "partial".

## M5 - Display/desktop daily driver

**Target.** `nvidia_rs_modeset` + `nvidia_rs_drm` drive a consumer card as a daily desktop: KMS modes, vblank,
PRIME, fbcon handover, suspend/resume, without Xid.

**Exit criteria.** The display column of the field reports shows a full session (compositor + game/video) on at
least two architectures, with no stock-driver fallback.

## M6 - Validation and release hygiene

**Target.** The 36-step gate, the kernel-object gate and the VM tests are the only release gate; no merge lands
without an automated review on the head.

**Exit criteria.** `tools/validate_all.sh` runs green on CI-equivalent hardware; the AGENTS.md §3 merge gate is
followed for every merge in a milestone.

## Current status

Status is the per-device table in [docs/PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md), not this page. This page is
the index: pick the milestone row that matches the target, read the named evidence document, and only then claim
progress.
