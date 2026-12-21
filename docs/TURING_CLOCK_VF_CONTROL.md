# Turing (TU102) clock/memory offsets and V/F control under GSP-RM — research note and test plan

Status: research note on `master` `c25c91a1` (2026-12-17), updated with the approved live VF-offset probe
result below. No raw register writes were performed. `[A]` = static analysis of this tree / upstream docs,
`[O]` = observed on the Quadro RTX 6000 (`10de:1e30`, TU102, VBIOS `90.02.4A.00.02`) in a VFIO guest,
`[T]` = stock driver observed on the same card. The approved live probe found that the GSP-RM domains are
exposed but their VBIOS/GFW delta bounds are `[0, 0]` kHz, so the existing clamped offset parameters are
no-ops on this card; nothing here authorizes raw BAR0/register writes, VBIOS edits, or fan/voltage experiments.

## Summary

- nvdriver already has two GSP-RM VF offset module parameters, `gpc_clk_offset_mhz` and
  `mem_clk_offset_mhz`, and they are **not chip-gated**: on the default `ga10x_gsp=1` path (which TU102 uses)
  they run the same GSP-RM control sequence used on Ada. The approved live probe below observed both
  domains on TU102 (GPCCLK index 0, MCLK index 1) with VBIOS/GFW delta bounds `[0, 0]` kHz, so the
  existing clamped offset parameters are no-ops on this card.
- The `disable_cuda_p2=1` opt-in (#1059) is a separate, already-proven TU102 gain: stock and nvdriver
  default hold P2 / 6500 MHz under CUDA; `disable_cuda_p2=1` keeps P0 / 7000 MHz and raises `cudaload`
  read from 610.6 to 658.7 GB/s (+7.9 %) and copy from 511.2 to 545.1 GB/s (+6.6 %) on this card `[O]`.
- The GV100 V/F / HBM NDIV work (`v100_hbm_ndiv`, `v100_p0_gpc_ndiv`, NAFLL and PMU V/F code) is pre-GSP
  Volta raw-register/PLL machinery and does **not** transfer to Turing GSP-RM, where clocks, V/F and power
  control live in GSP-RM firmware. On Turing the host-side GSP-RM surface is the clock-domain offset
  control trio plus ordinary routed device controls.
- Under the 220 W board cap the card is power-bound on fp32 GEMM (214–223 W observed), so core V/F offsets
  are expected to have little or no effect on compute-bound work; memory offsets act on a much smaller
  power share and could still improve decode/bandwidth-bound work if the domains exist.

## What is already implemented for GSP-RM

### Module parameters `[A]`

`kernel-open/nvidia/gpu_owner.c:724-731`: both are load-time `int` module parameters, default 0, mode 0444
(not runtime-writable), with accessors `nv_rs_gpc_clk_offset_mhz` / `nv_rs_mem_clk_offset_mhz`
(`gpu_owner.h:55-56`, consumed by `src/nvidia/kernel/ga10x.rs:55-68`). Description:
- `gpc_clk_offset_mhz`: "GPCCLK VF offset in MHz, clamped to VBIOS bounds".
- `mem_clk_offset_mhz`: "effective VF offset matching NVML `nvmlDeviceSetMemClkVfOffset` (1000 = +500 MHz
  real GDDR6), clamped to VBIOS bounds".

`disable_cuda_p2` is `gpu_owner.c:720-723` (default 0): it intercepts
`NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL` (`0x0080_1909`) in `gsp_route::pre`
(`src/nvidia/kernel/gsp_route.rs:2119-2126`) and returns NV_OK without forwarding to GSP-RM; the native
fallback reconcile path is `gsp_route.rs:4080`. There is no chip gate.

### Where the offsets are applied `[A]`

`Ga10xGpu::apply_boot_clock_offsets_locked()` (`src/nvidia/kernel/ga10x.rs:454-540`) runs once per GSP-RM
session from `publish_facts()` (`ga10x.rs:3052-3060`) — i.e. the `ga10x*.rs` path that TU102 uses with
default `ga10x_gsp=1` (`kernel-open/nvidia/ga10x_adapter.c:34-36`). There is **no chip-family or GSP-release
gate**; the only conditions are:
- both offsets zero → skip before any RPC (`ga10x.rs:461-465`), so the default path sends nothing;
- the three control IDs must have the expected parameter size in the active ABI's table (`ga10x.rs:469-486`).
  On the 580 path `0x2080_9029` (904 bytes, `src/nvidia/src/rmapi/control_table.rs:1382`),
  `0x2080_9030` (1544, `:1387`) and `0x2080_d031` (1544, `:1644`) are all present, so `sizes_ok` is true
  for Turing just as for Ada; in GMCAPI/615 mode an absent entry is tolerated (`ga10x.rs:467-474`);
- a live client/subdevice (`ga10x.rs:487-490`).

The sequence is pure GSP-RM RPCs (no BAR0 writes):
1. `0x2080_9029` GET_INFO → parse the programmable-domain mask and per-domain VBIOS `[min_khz, max_khz]`
   for GPCCLK (`0x1`) and MCLK (`0x10`) (`src/nvidia/src/gpu/gsp_clk_offset.rs:23-34,75-107`);
2. `0x2080_9030` GET_CONTROL → patch the `delta_khz` field at `+0x08` of the 48-byte domain records,
   clamped to the VBIOS range (`gsp_clk_offset.rs:46-58` `clamp_khz`, `:128+` `patch_control_offsets`;
   GPC is MHz × 1000 kHz, MCLK is offset × 500 kHz per the NVML effective-offset semantics);
3. `0x2080_d031` SET_CONTROL (`ga10x.rs:492-533`).

The failure and partial-domain paths differ and are logged separately. If the `0x2080_9029` RPC itself
fails (non-zero status or no copyback), or its reply does not parse, the block is skipped,
`boot_clk_offsets_applied` stays unset, no bounds log is emitted, and no GET_CONTROL/SET_CONTROL is sent.
If `0x2080_9029` succeeds, `ga10x.rs:499-500` logs `GSP clock VBIOS bounds gpc (min_khz, max_khz, index)`
and `... mclk ...` for each domain present; a missing domain or an empty `progMask` leaves only that
domain unpatched while a present domain can still be patched. `0x2080_9030` GET_CONTROL then runs;
`patch_control_offsets` patches only domains that are present, programmable and have a non-zero clamped
value. `patched_mask == 0` marks the parameters applied and skips `0x2080_d031` SET_CONTROL with no
offsets log; a non-zero mask sends SET_CONTROL and logs `GSP clock offsets (gpc_khz, mclk_khz, mask,
status)` (`ga10x.rs:526`). A missing offsets log alone does not distinguish a zero clamp from an RPC or
GET_CONTROL failure: diagnose each domain from its bounds log and the GET_INFO/GET_CONTROL status.

### Other GSP-RM clock/perf controls in this tree `[A]`

- NVML `nvmlDeviceSetGpcClkVfOffset` / `SetMemClkVfOffset` route as ordinary device controls to GSP-RM; the
  615-mode report notes they "work on master as they are" (`docs/FIELD-REPORT-rtx-4050-laptop-ad107-615.md:44-47`).
  No `RmEnableDynamicPstate` or `0x2080_029c` implementation exists in the tree (grep finds none).
- `unlock_ada_tensor` / `unlock_tensor_fp32_acc` (`gpu_owner.c:705-709`) is the Turing/Ampere/Ada SM
  speed-select FP32-accumulate Tensor Core unlock, run on the GSP paths (`ga10x_gsp.rs:4115-4163`, with
  a read-only `pre-GSP tensor speed-select probe` log). A Quadro workstation die is expected to report
  `AlreadyUnlocked` or `PlmLocked`; it is not a clock/V-F control.
- No partition/dynamic-pstate registry keys are wired beyond the clock-domain offsets above.

## GV100 V/F framework and applicability to Turing `[A]`

- `v100_hbm_ndiv` (`gpu_owner.c:228-272`, runtime 0644 per-BDF map), `v100_p0_gpc_ndiv`
  (`gpu_owner.c:481-497`, default 511 = VBIOS VPSTATE auto, hard cap 172 = 1290 MHz) and `v100_pmu_power`
  (`gpu_owner.c:522-525`) feed the pre-GSP GV100 bring-up path (`src/nvidia/kernel/pmu_bringup.rs:5738+`).
- `src/nvidia/src/gpu/hbm_clock.rs:1-24` implements the GV100 HBM2 NDIV unlock via a write-only multicast
  PLL write (`0x98BC98`) with `PMC_BOOT_0` canary, 16-FBPA lock polling, readback and rollback
  (78/80/82 = 1053/1080/1107 MHz). NAFLL `SW_OVERRIDE_NDIV`, PMU VOLT V/F scaling and the 5 Hz power-cap
  governor are GV100-only (`docs/v100-notes.md`, `docs/PARITY_AND_UNLOCKS.md`).
- None of this runs on TU102: Turing clocks/V/F are owned inside GSP-RM, and the host has no NDIV/PLL
  equivalent. The only upstream-compatible Turing surface is the GSP-RM clock-domain offset framework above
  (plus routed NVML controls).

## What TU102 measurements already show `[O]` `[T]`

On the Quadro RTX 6000 in a VFIO guest, matched 580.178.04 userspace and GSP-RM `580.178.04` (held 6.12.122
kernel, 220 W cap, fan 98–100 %; see the TU102 field report, PR #1861 and follow-ups):
- stock 580 default: `cudaload` read **610.5 GB/s**, copy **511.5 GB/s**, fp32 **15927.6 GFLOPS**,
  P2 / 6500 MHz; stock 620 default: 610.7 / 511.4 / 16058, P2 / 6500.
- nvdriver default (`disable_cuda_p2=0`): 610.6 / 511.2 / 15996.1, P2 / 6500 in-kernel.
- nvdriver `disable_cuda_p2=1`: steady **P0 / 7000 MHz**, read **658.7 GB/s** (+7.9 %), copy
  **545.1 GB/s** (+6.6 %), fp32 15857.2 at the 220 W cap (66–72 °C), no Xid. Stock 620 with application
  profile key `0x166c5e=0` gave 659.1 / 545.5.
- The CUDA matrix additionally showed the CUDA limit control dominates the stock default P2 behaviour; the
  approved live probe below confirmed that the offset parameters are no-ops on this TU102 card because
  their VBIOS bounds are `[0, 0]` kHz.

Why power cap matters: fp32 GEMM already draws 214–223 W at P0, so the board is power-bound and GSP-RM
backs clocks off to stay inside the cap; a GPC V/F offset moves the target curve but is expected to yield
≈0 on compute-bound work. GDDR6 clock power is a small share of 220 W and read/copy are bandwidth-bound,
so a memory offset can still convert to GB/s if the MCLK domain is exposed and the card tolerates it.

## Test plan for the VFIO guest (historical plan; live probe approved and executed)

Rules: fan 100 % via `nvmlDeviceSetFanSpeed_v2` and readback (98–100 %), `nvidia-smi -pm 1` + `-pl 220`
verified (`Current Power Limit 220.00 W`), abort and cool at **≥ 90 °C** or at (GPU slowdown temperature − 2 °C) if lower, or on any thermal/HW
slowdown event, logging 83–89 °C as normal (current rule); the approved probe below ran under the earlier,
more conservative ≥ 82 °C envelope that applied before this rule was raised. Stop on any Xid/oops/RC and
restore stock 580.178.04 modules. No VBIOS/sysfs reset, no raw BAR0/register writes. Because the offsets are
0444 module parameters, each arm is an `rmmod`/`insmod nvidia_rs` with
`pci_target=0000:01:00.0 runtime_engines=1 uvm_sysfs_compat=1 driver_version=580.178.04` plus the arm
parameters; stock userspace/libcuda 580.178.04 stays. Per arm: verify `nvidia-smi -q` has 0
`Invalid Argument`, run `cudaload read/copy/fp32` (4–6 s each, fan 100 %, cap verified) and record
P-state, memory/gfx/SM clocks, power, temperature, throttle reasons, and dmesg error scan.

The first live step was **Probe 1 — does TU102 expose the clock domains at all?** (arm 2 below; executed by
the approved probe): dmesg was expected to show `GSP clock VBIOS bounds gpc ...` and `... mclk ...`
(`ga10x.rs:499-500`) and `GSP clock offsets (gpc_khz, mclk_khz, mask, status)` (`ga10x.rs:526`) with status 0
and the mask bits set. The probe observed both bounds logs with `[0, 0]` kHz bounds; the clamped offsets
therefore produced `patched_mask == 0`, no SET_CONTROL and no offsets log. A missing offsets log alone does
not prove domain absence (zero bounds clamp to the same outcome, and a failed RPC or GET_CONTROL also emits
no offsets log): diagnose each domain from its bounds log and distinguish an RPC failure from a zero clamp.
With both domains present and zero-bounded, the remaining offset arms are no-ops on this card and no further
negative experiments are needed.

| Arm | Parameters (in addition to defaults above) | Expected | Risk / note |
|---|---|---|---|
| 0 | none (baseline, already have) | 610.6 / 511.2 / 15996 | none |
| 1 | `disable_cuda_p2=1` | P0/7000, 658.7 / 545.1 (re-verify) | low; proven |
| 2 | `disable_cuda_p2=1 mem_clk_offset_mhz=500` | +~2–4 % bandwidth **iff** domains exposed; check `GSP clock offsets` log | low–med; probe 1 |
| 3 | `disable_cuda_p2=1 mem_clk_offset_mhz=1000` | further bandwidth if stable, watch temp/power and Xid | med |
| 4 | `disable_cuda_p2=1 gpc_clk_offset_mhz=100` | fp32 ≈0 at 220 W; check whether gfx clock rises under load | med; stability |
| 5 | `disable_cuda_p2=1 gpc_clk_offset_mhz=100 mem_clk_offset_mhz=500` | combined conservative step | med |
| 6 | live NVML `-lgc/-lmc` on a running session (no reload) | informational: whether 580 GSP-RM Turing accepts live controls | low |

The VBIOS clamp itself is exercised by offline host unit tests for `clamp_khz` and
`patch_control_offsets`; no live negative-control arm is needed.

Caveats from other Turing/Ada reports: the VBIOS clamp is not a safety guarantee — on AD106 the bounds
read `[-1000000,+1000000]` kHz GPC / `[-1000000,+3000000]` kHz MCLK and `+400` MHz GPC alone caused an MMU
fault + RC (`docs/FIELD-REPORT-rtx-4070-mobile-ad106.md:51-56`). Start with one small memory step, never
combine a large GPC and memory step, and watch dmesg after each arm. Known pre-existing nvdriver gaps
(managed allocation >256 MiB error 999; second context in one process `RM_MAP_MEMORY 0x1f`; 620 GSP-RM
not wired on Turing) are documented in the TU102 field report (PR #1861 and follow-ups) and are out of
scope for this clock note.

## Live probe result (approved live probe, VFIO guest, 2026-12-17) `[O]`

The user approved the live probe; it ran in a VFIO guest with nvdriver `master` plus the two follow-up fixes (matched 580.178.04
userspace/GSP-RM, fan 100 %, `-pm 1` + `-pl 220` read back as 220 W, abort at >=82 °C under the historical envelope that applied before the rule was raised to >= 90 °C or
(slowdown temperature - 2 °C), no register/VBIOS writes) and `disable_cuda_p2=1`:

| Arm (loaded module parameters) | Read GB/s | Copy GB/s | fp32 GFLOPS | P-state / mem | Temp max | GSP clock log |
|---|---:|---:|---:|---|---:|---|
| 0: `disable_cuda_p2=1` | 659.0 | 546.3 | 15771.0 | P0 / 7000 | 75 °C | none (no offsets requested) |
| 1: + `mem_clk_offset_mhz=500` | 659.1 | 545.4 | 15923.6 | P0 / 7000 | 69 °C | `bounds gpc 0 0 0 0`, `bounds mclk 0 0 1 0`; no offsets line |
| 2: + `gpc_clk_offset_mhz=100` | 659.1 | 545.5 | 15896.2 | P0 / 7000 | 71 °C | same zero bounds; no offsets line |

- `0x2080_9029` returns both programmable domains (GPCCLK index 0, MCLK index 1), but their
  `freq_delta_min_khz..freq_delta_max_khz` bounds are **0..0 kHz** on this TU102 card/VBIOS/GFW.
  `DomainRange::clamp_khz` therefore clamps the requested +500 MHz effective MCLK / +100 MHz GPCCLK
  offsets to 0 kHz; `patch_control_offsets` produces `patched_mask = 0`, so no `0x2080_d031` SET_CONTROL is
  sent. The missing `GSP clock offsets ...` log line is consistent with `patched_mask == 0`; the zero
  bounds logs above, not the missing offsets log, establish the zero clamp.
- Within noise the three arms are identical, confirming the parameters are silent no-ops here. No Xid,
  MMU fault, RC, CUDA error or temperature abort occurred; teardown was clean (`rmmod` 0, `fwsec-sb` 0 0,
  `booter-unload` result 0, WPR2 hi 0) and stock 580.178.04 restored.
- This matches the earlier `[T]` observation that the Quadro RTX 6000 offers a `0 - 0` clock-offset range
  under stock. Working runtime core/memory offset support on TU102 would therefore need a new user-approved
  design that either sends offsets beyond these zero VBIOS bounds (if GSP-RM accepts them) or finds another
  GSP-RM path; simply passing the existing module parameters cannot change clocks on this card.

## Approval items

- **Live offset probe (TU102) — approved and executed:** result above: domains exposed but VBIOS
  bounds are `[0, 0]` kHz; existing clamped offset parameters are no-ops on this card. Any attempt to bypass
  or override the zero bounds is a separate approval item (not attempted).
- **Anything beyond the GSP-RM controls:** raw PLL/NDIV/voltage register work, VBIOS V/F edits,
  or fan-curve overrides are out of scope for nvdriver (upstream safety rules / user decision); the GV100
  NDIV code is not applicable to GSP-RM Turing and would need a separate design and explicit user approval.

## References

- `src/nvidia/kernel/ga10x.rs` (`apply_boot_clock_offsets_locked`, `publish_facts`), `ga10x_adapter.c`
- `src/nvidia/src/gpu/gsp_clk_offset.rs` (`clamp_khz`, `patch_control_offsets`)
- `kernel-open/nvidia/gpu_owner.c` (`disable_cuda_p2`, `gpc_clk_offset_mhz`, `mem_clk_offset_mhz`,
  `v100_hbm_ndiv`, `v100_p0_gpc_ndiv`, `v100_pmu_power`), `src/nvidia/kernel/pmu_bringup.rs`
- `src/nvidia/src/gpu/hbm_clock.rs`, `docs/PARITY_AND_UNLOCKS.md`, `docs/v100-notes.md`
- TU102 field report in PR #1861 and follow-ups (bring-up, matched 580, CUDA matrix),
  `docs/FIELD-REPORT-rtx-4060-ad107-desktop-video.md`, `docs/FIELD-REPORT-rtx-4070-mobile-ad106.md`
  (clock offset precedent and 220 W/power-cap caveats)
