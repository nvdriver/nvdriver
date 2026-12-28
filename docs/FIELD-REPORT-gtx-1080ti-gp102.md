# Field report: GTX 1080 Ti (GP102, 10de:1b06), VBIOS 86.02.39.00.9E — Boost 3.0, Gen3, opt-in SM VF offset

Status: **tested and working**. Written 2026-12-19 against the cleaned series on
`gp102-boost3-pr` (stacked on #530; content from `95dfb435`). Everything below was
measured on the test system described; nothing is extrapolated from another host.

Tags: `[O]` observed on the card (live silicon), `[A]` static/emulated analysis.

> **Correction (2026-12-21, live test-VM measurement):** the `~6 W` idle-power "gap"
> quoted in earlier sections is mostly a measurement-basis artifact. Stock
> `nvidia-smi power.draw` is the channel-0 record of RM `0x2080a613`;
> `params+0x8` is also channel 0 on this card (the thermal `+0xde0` mask is `0x1`),
> not the board sum. Stock's own per-channel records give channel-0+channel-1
> ~15.8 W at P8 against our 3-channel hwmon sum ~17.15 W, leaving a ~1.3 W residual
> (and pure stock after a bus reset reads 17.85 W on channel 0 alone). See the final
> section for the live per-channel table and the targeted P8 register comparison.

## Environment

| Item | Value |
|---|---|
| GPU | 1× NVIDIA GeForce GTX 1080 Ti (GP102), `10de:1b06`, VBIOS `86.02.39.00.9E` |
| Test system / kernel | Debian kernel `6.12.122+deb13-amd64`, x86_64 |
| Stock comparison | stock `nvidia.ko` `580.95.05` with the same userspace (`libcuda`/`libnvidia-ml` `580.95.05`); the repository parity target is `580.178.04`, the test system's stock driver is `580.95.05` |
| nvdriver options | `uvm_sysfs_compat=1 runtime_engines=1 pci_target=* gp10x_fan_pmu=1 force_pcie_gen=3 gp10x_boost3=1 gp10x_mclk_p0=3 gp10x_boost3_sm_offset_mhz=75` |
| Workload | Local LLM inference: streaming decode (600 tokens) and fresh uncached prefill (2K/8K/32K/100K prompts), `nvidia-smi` and hwmon sampled during load |
| Inference harness | Strata Terminal `0.2.32` (`strata serve`, control `0.1.82`, engine `0.1.81`, shape `q4_lite`, CUDA 12), MTP speculative decoding (`--spec 3`, `--spec-min-p 0.5`) |
| Model | `qwen4-35b-a3b-abliterated-ud-q4_k_m` from `SC117/Qwen4-35B-A3B-abliterated-UD-GGUF` @ `f0341d188c5a9b7b1189705216afc071a94646c7`, shard 1 sha256 `93808e18f16e4b34ed3a40d016f1eaa4464e520ccc4b247cba1d842d71137f4a` |
| KV cache | `q4_0` (`--kv q4_0 --kv-resident 16384`, context `1,048,576` cells per QSA layer; remainder streamed from pinned host RAM); fresh prefill is cold-cache, decode follows the prompt prefill; TTFT in the idle-park follow-up was `189 ms` cold vs `78 ms` warm; peak VRAM not recorded |

## What the driver reads from the ROM `[O]`/`[A]`

- **Factory OC v1.0** (`BIT 'P' +0x98`): 254 MHz GPC2CLK delta, bounded by the `BIT 'C'`
  Clock Domains overclock range. With `gp10x_boost3_sm_offset_mhz=75` (150 MHz GPC2CLK) the
  ladder top reaches 2100 MHz SM. `[A]` parser + `[O]` values.
- **Power Policy 3.x TGP envelope**: min 125 W, rated 250 W, max 375 W (the `nvidia-smi`
  default/max limits agree). `MAX_POWER_LIMIT_MW` accepts VBIOS tables up to 400 W.
- **PMGR fn `0x08`** (`PWR_MONITOR_GET_STATUS`, unit `0x18`): board power sampled from the
  active INA3221 channels (mask `0x07`) before the class `0x28` super-surface query. Bring-up
  notes `0x4c47_0280..0284` log the route/mask/total/per-channel readings once per change.

## Observed `[O]`

- **Clocks under load**: core `2100 MHz` in decode, `5508 MHz` memory (`gp10x_mclk_p0=3`,
  VBIOS P0 5508 MHz vs stock 5514 MHz at the same +800 offset), PCIe `Gen3 8.0 GT/s` x16
  (H2D 8.2 GB/s; the boot Gen1 link was 3.3 GB/s). Bring-up note `0x4c47_028c` reports
  `before/target/after` of the link override.
- **Power**: 375 W limit accepted and reported (`nvidia-smi` current = max = 375 W,
  hwmon `power1_cap=375000000`). Under prefill the board draws up to ~390 W measured by
  hwmon (the stock driver reports the same peak); `nvidia-smi` `power.draw` under nvdriver
  clamps its instantaneous field at 300 W in this build.
- **Temperature**: 32–41 C under the tested loads; well below the
  VBIOS 84 C thermal target.
- **Idle**: `P0` 2100 MHz / 5508 MHz / ~115 W (nvdriver does not yet implement the stock
  idle P8 transition; power cost only, not a throughput difference). See the follow-up
  below: Boost 3.0 now parks at the verified P8 baseline (`607 MHz` / `405 MHz` / ~24 W)
  after `idle_pstate_delay_s` and wakes on GPU activity.

## Paired A/B against stock `580.95.05` (same boot, RAM at 2200 MT/s) `[O]`

Medians of 5 decode trials and 3 prefill trials per size (ranges in parentheses).

| Workload | nvdriver | stock `580.95.05` | delta |
|---|---:|---:|---:|
| decode 600 tok, tok/s | 69.4 / 66.6 (61.8–70.8) | 70.6 (68.2–74.2) | -2 to -5% |
| prefill 2K, tok/s | 786.9 / 780.6 (778.7–834.8) | 757.0 (731.9–765.1) | +3.5% |
| prefill 8K, tok/s | 881.7 / 881.9 (869.8–888.7) | 905.8 (900.7–914.7) | -2.7% |
| prefill 32K, tok/s | 878.2 / 875.1 (874.9–883.2) | 912.4 (911.4–918.3) | -3.8% |
| prefill 100K, tok/s | 832.0 / 831.8 (829.8–832.1) | 879.7 (879.4–884.8) | -5.4% |

Clocks under load during prefill 32K: nvdriver GPC mean 1991 MHz (min 1582 MHz) vs stock
mean 2063 MHz (min 1999 MHz); board power hwmon mean 272–287 W (max 392–432 W) vs stock
`nvidia-smi` mean 305 W (max 390 W).

## Limitations

- Single card and single host; one boot per driver phase. The prefill gap is real at 8K+ but
  the 2K result is inside the trial spread.
- Raw per-trial inference results are not committed to this PR; the tables in this report are
  the reviewed summaries.
- The stock driver version on the test system is `580.95.05`, not the repository's
  `580.178.04` reference; the comparison is against the installed stock driver.
- `nvidia-smi` `power.draw` under nvdriver clamped at 300 W in the Part A build (the
  `0x2080a613` builder clamped at 300 W); a later commit raises that ceiling to 500 W so
  nvidia-smi matches the live PMGR/INA3221 sample. hwmon `power1_average` is the live
  sample and is the number used above.
- `gddr5x_timing_profile=1` was not enabled for these runs. On 2026-12-19 the signed
  runtime logged `Pascal GDDR5X timings applied (profile=1): t0 12 -> 20, t1 3 -> 5`
  before the engine started; one 10-token request completed (33.2 tok/s) and the next
  request produced no engine completion (`reply ok: False`) with no kernel Xid. The
  values are applied at first open, before any runtime baseline exists, so this is not a
  restore-ordering problem; the timing values themselves are not verified against stock,
  which leaves the VBIOS timings at P0. It remains opt-in and off.

## Follow-up: proportional power backoff in the Boost 3.0 governor (2026-12-19) `[O]`

The Part A A/B exposed the prefill gap: during 32K prefill nvdriver's GPC clock histogram
spent 9/75 samples at the rated 1582 MHz floor and max power was 392-432 W on hwmon, while
stock held a 2063 MHz mean (min 1999 MHz) at a 305 W mean. The governor's rule for a sample
above `limit + 25 W` (400 W at the 375 W limit) dropped straight to the rated point; at the
2100 MHz / 1062.5 mV ladder top a prefill burst reaches ~431 W, so the governor repeatedly
cliff-dropped 14 bins to 1582 MHz and then ramped +6 bins per 200 ms tick back to the top.

The governor now applies a proportional 4..=14-bin drop for a sample above `limit + 25 W`
(a severe +150 W overshoot still reaches rated) and settles near the top of the ladder.
Same-boot re-measurement after the fix (3 prefill trials per size):

| Workload | nvdriver before fix | nvdriver after fix | stock `580.95.05` | after vs stock |
|---|---:|---:|---:|---:|
| prefill 2K, tok/s | 783.8 | 823.5 (803.0-827.2) | 757.0 | +8.8% |
| prefill 8K, tok/s | 881.8 | 898.1 (878.9-899.7) | 905.8 | -0.9% |
| prefill 32K, tok/s | 878.2 | 895.8 (894.7-897.3) | 912.4 | -1.8% |
| prefill 100K, tok/s | 831.9 | 855.9 (855.4-856.0) | 879.7 | -2.7% |

After the fix, 32K prefill clock mean was 2077.9 MHz (min 2012, max 2100; no 1582 MHz
samples), hwmon power mean 316.8 W (max 411.9 W; `nvidia-smi` sampled at 0.5 s read mean
284.9 W, max 348.7 W and no longer clamps at 300 W), temp max 41 C. Decode stayed at 2100 MHz
core / 5508 MHz memory; its re-measurement was noisy (67.0 then 65.6 tok/s median) with a
concurrent background I/O/memory-pressure load, and the governor change does not
affect a decode that stays below the power limit.

## Follow-up: 3-trial same-boot A/B and boosted slave clocks (2026-12-20) `[O]`

The earlier single-sample prefill comparison above put the gap at 8%; a 3-trial same-boot
A/B at RAM 3200 MT/s (decode 5 trials, prefill 3
trials per size, stock and nvdriver and the post-change nvdriver build) shows decode and
2K clearly ahead, 8K equal, and 32K/100K ~1.2% behind:

| Workload | stock `580.95.05` | nvdriver before | nvdriver after | after vs stock |
|---|---:|---:|---:|---:|
| decode 600 tok, tok/s | 77.7 | 80.3 | 81.2 | +4.5% |
| prefill 2K, tok/s | 767.4 | 839.1 | 838.7 | +9.3% |
| prefill 8K, tok/s | 907.6 | 906.8 | 910.7 | +0.3% |
| prefill 32K, tok/s | 914.4 | 899.6 | 903.3 | -1.2% |
| prefill 100K, tok/s | 871.7 | 857.2 | 861.3 | -1.2% |

Root cause of the remaining 32K/100K delta: the Boost 3.0 ladder clamped the slave clocks
(XBAR/SYS) to the P-state maxima (P0 max 3695/3417 MHz), while stock raises them with the
master (XBAR 4050-4126 MHz, SYS 3569-3645 MHz at 2100+ MHz GPC; stock also reaches 4278 MHz
GPC2 = 2139 MHz SM during a prefill boost, above P0's 3822 MHz maximum plus the 404 MHz
ladder delta). The boosted ladder now follows the evaluated VF point plus the delta up to
`MAX_BOOST3_GPC2_MHZ` and passes a higher slave upper bound, so XBAR/SYS rise above their
P-state maxima with the master. Temp max stayed <= 42 C under the A/B.

## Follow-up: Boost 3.0 idle park and 20 ms wake (2026-12-20) `[O]`

With a resident CUDA context (loaded and idle between requests) the Boost 3.0
runtime held the last boosted point indefinitely — `P0` 2088-2100 MHz GPC / 5508 MHz MCLK /
~117 W / 44 C — because the closed-loop governor only follows power and thermal headroom,
and the CUDA Subdevice keeps its `PERF_BOOST` reference across requests; the existing
owner-release restore therefore ran only when the context closed.

The GP102 runtime clock now runs an idle-park state machine
(`src/nvidia/src/gpu/gp10x_idle_park.rs`) on the 200 ms boost tick. `NV_PGRAPH_STATUS`
(`0x400700`) and bit 31 of `NV_PFIFO_ENGINE_STATUS` (`0x2640`) — the registers behind the
hwmon `gpu_util_pct` fallback — plus the RM activity epoch sample GPU activity. After
`idle_pstate_delay_s` (default 5 s, the existing module parameter) of quiet samples while a
boost owner is held, the runtime restores the verified baseline: FLL baseline
`607 MHz` core, MCLK SEQ3+SEQ4 to `405 MHz`, `0.700 V` rail. While parked the runtime
worker polls every 20 ms (`nv_rs_runtime_set_wake_tick` in `gpu_owner.c`); the first active
sample (or a new boost acquire) wakes directly to the saved boosted ladder point, clamped
to the live voltage ceiling and floored at rated, so the ladder does not re-climb from
rated. The verbose per-step raise bring-up notes are suppressed during the wake because
each serial-console line costs ~6 ms and stretched the P8-to-P0 transition from ~100 ms to
~220 ms; new notes `4c4702c0`..`4c4702c5` record park, wake, failure, trigger and deep idle. Teardown,
owner release, thermal latches and rollback paths clear the wake poll and fall back to the
existing restore/retirement logic.

Same-boot measurements on the card `[O]`:

| State | GPC | MCLK | Board power (hwmon) | Temp |
|---|---:|---:|---:|---:|
| Idle before (context open) | 2088-2100 MHz | 5508 MHz | 116.5-117.2 W | 34-44 C |
| Idle after park (10 s quiet, hwmon) | 607 MHz | 405 MHz | 23.4-24.0 W | 27-28 C |

Idle samples were stable at `607 MHz / 405 MHz / 23.4-24.0 W / 27-28 C`; `nvidia-smi`
(non-idle-instrumented) reports `P0 607 MHz / 405 MHz / 25 W`, and hwmon
`gpu_util_pct`/`mem_util_pct` are 0. The board power limit stays 375 W.

The full A/B suite (same protocol with hwmon-only idle sampling and the same saved
prompts) on the parked build:

| Workload | prior nvdriver (2026-12-20) | idle-park build | delta |
|---|---:|---:|---:|
| decode 600 tok, tok/s | 81.2 | 80.4 (80.4, 81.6, 69.2, 84.3, 79.1) | noise |
| prefill 2K, tok/s | 838.7 | 842.1 (816.4, 842.1, 844.6) | +0.4% |
| prefill 8K, tok/s | 910.7 | 909.4 | -0.1% |
| prefill 32K, tok/s | 903.3 | 901.0 (901.0, 900.4, 904.0) | -0.3% |
| prefill 100K, tok/s | 861.3 | 859.2 | -0.2% |

Clocks under load stayed at `2100 MHz` core (decode 100% of samples) and `5508 MHz` memory;
32K prefill GPC mean was 2077.2 MHz (min 2025, no 1582 MHz floor samples), hwmon power mean
305.1 W (max 349.6 W), temp max 41 C.

Idle-wake path `[O]`: the worker's 20 ms poll was observed at 23-27 ms between samples; a
fresh 2K prefill after 10 s idle measured 812-816 tok/s vs 824 tok/s back-to-back with
fresh prompts, a fresh 32K prefill after idle 910.4 vs 916.6 tok/s warm, and a 600-token
decode after 10 s idle had 189 ms TTFT vs 78 ms warm (server decode rate 83.0 vs 73.0 tok/s,
within draft-acceptance variance). `nvidia-smi --query-gpu` itself opens a short-lived RM
client that wakes the parked runtime for ~5 s, so idle numbers above were sampled from
hwmon only. No Xid, oops or quarantine occurred and module unload stayed clean.

Limitations at the time of the first park commit: the parked core clock was the boot FLL
baseline (607 MHz), not stock's 139-303 MHz P8 point, so idle power was ~24 W rather than
stock's ~12 W. The deep-idle follow-up below steps the core FLL to the VBIOS P8 minimum
(139 MHz core) at the unchanged boot rail, reaching ~19.3 W; the remaining gap to stock
was not closed before the 2026-12-20 450 mV experiment hung the card (see below). The
P8->P0 voltage+SEQ2 transition still takes ~100 ms after the first activity sample (a
spin-kernel probe detected the busy registers ~90-100 ms after launch at P8).

## Follow-up: teardown clock-snapshot acceptance and direct-unbind stop (2026-12-20) `[O]`

A direct unbind/module unload in boot `-1` failed teardown on the pre-PMU clock snapshot
compare (`runtime worker teardown failed (-5); GPU session quarantined`, `GP107 retirement
failed, reboot required before reuse or unload`): after the PMU/firmware normalized the
FLL request words (mode 3 -> 1, bit 29 cleared, GP102 has no bit 16 lock bit) the raw
snapshot no longer matched even though the frequency was restored. The request words are
now compared by coefficient with a valid mode 1|3 (VID/control exact, GP102 control uses
the enable bit only), the mismatch words are logged through bring-up notes
`0x4c47_02b0..02b3`, and `nv_rs_gpu_owner_begin_remove` stops and joins the runtime worker
before `nv_rs_rmapi_node_gpu_remove` withdraws the RMAPI node.

## Follow-up: deep idle to the VBIOS P8 minimum clocks (2026-12-20) `[O]`

The idle park from the previous commit restored only the boot snapshot (607 MHz core,
405 MHz MCLK, 693.75 mV rail, ~24 W), while stock idles the same card at P8 `139 MHz` core
/ `405 MHz` MCLK / `~11.5-12.3 W`. The GTX 1080 Ti VBIOS `86.02.39.00.9E` P8 state
(id 8) gives the core clock bounds `GPC2CLK 278..=1215 MHz`, `XBAR2CLK 1088..=1215 MHz`
and `SYS2CLK 1088..=1215 MHz`; the stock P8-minimum CLK_0b request fixture already uses
`278/1088/1088 MHz` (139 MHz SM). The runtime clock now selects that deep point after the
baseline restore:

- `gp107_clock_transition::p8_min_operating_point` reads the boot P-state
  (`ClockPstates::initial_id`, P8), takes each domain's `min_mhz`, rounds it down to the
  FLL grid (`278 MHz` GPC2CLK = `139 MHz` core, `1088 MHz` XBAR2CLK, `1088 MHz` SYS2CLK)
  and clamps it to the baseline clocks. The logic rail is the unchanged boot/P8 rail
  (`693.75 mV`, duty `0x3f`); the park does not lower the rail.
- `ClockHardware::enter_deep_idle` issues a descending CLK_0b request from the restored
  baseline and verifies all six GPC controllers plus XBAR/SYS read back at the target; a
  failure restores the boot baseline clocks and logs note `4c4702c4` (deep target entered,
  GPC2CLK kHz) or `4c4702c5` (selection/transition failure). The deep state is separate
  from `baseline` so wake/teardown still restore the pre-PMU snapshot; `raise_to` keeps
  the boot baseline when waking from deep idle, and `restore_gp102` forces the FLL restore
  when `deep_idle` is set. The idle-park state machine and 20 ms wake poll are unchanged.
- `decode_nafll_khz` now accepts `ndiv` down to 1 (previously 40), so the live NAFLL
  telemetry publishes the 139 MHz P8-minimum clock (previously the 278 MHz ndiv 11 read
  would have been dropped as invalid).

Hardware evidence on the card with a resident CUDA context (`[O]`, hwmon only, no `nvidia-smi`
polling):

| State | Core | XBAR/SYS | MCLK | Rail (hwmon `in0_input`) | Board power (hwmon) | Temp |
|---|---:|---:|---:|---:|---:|---:|
| Park at boot baseline (before) | 607 MHz | 1215 MHz | 405 MHz | 693 mV | 23.4-24.0 W | 24-28 C |
| Deep idle after park (after) | 139 MHz | 1088 MHz | 405 MHz | 693 mV | 19.3-19.6 W | 24-25 C |

The deep park succeeded on every park cycle (`4c4702c4 00043df0` = 278 MHz GPC2CLK,
GPC/SYS/XBAR readback verified) with no Xid or oops. The remaining ~7.8 W gap to stock's
~11.5-12.3 W at the same reported clocks was not explained by the 50 Hz worker telemetry
refresh: throttling that refresh to 200 ms while keeping the 20 ms activity sampling left
idle power at 19.3 W.

Limitations and the 450 mV experiment (2026-12-20): the GPC V/F program's lowest point is
`607 MHz GPC2CLK @ 450 mV`; requesting that 450 mV rail while parked at `278/1088/1088 MHz`
was accepted by VOLT validate but hung the GP102 on the set/next PMU request (PMU error
`0x40`, `lspci` `DevSta TransPend+`, `UESta CmpltTO+`). Teardown failed and the runtime
quarantined the session (`GP107 retirement failed, reboot required before reuse or unload`).
The 450 mV rail change was reverted and is not in this commit; the park keeps the boot
rail (`693.75 mV`) and `enter_deep_idle` refuses any target whose rail differs from the
baseline. Wake latency and the decode/prefill A/B were not re-measured after the deep-idle
change because the host required a reboot after the 450 mV hang; they must be re-verified
after reboot (the wake path and 20 ms poll are unchanged from the measured park build).
Stock's exact P8 idle rail was not measured (stock's NVML exposes no voltage counter on
this board), so whether the remaining gap is rail voltage, uncore clock gating or another
P8 power state remains open.

Candidates for the remaining ~7.8 W gap (all to be checked after reboot; do not lower the
rail below the 693.75 mV boot floor):

- Uncored/video domains: the VBIOS P8 state also bounds HAL domain 4 (810..=1296 MHz) and
  domain 7 (video, 405..=1080 MHz); the park's CLK_0b request carries only GPC2CLK, XBAR2CLK
  and SYS2CLK. Read the live domain clocks while parked (RM `0x20809004` / NAFLL telemetry)
  and compare with the P8 minima; if they stay at P0 values, extend the park.
- P8 performance/power state: our park changes FLLs only and leaves the Boost 3.0 VFE/PERF
  context active. Stock's P8 transition probably also applies the PMU P-state / VFE target
  and engine/partition clock or power gating (GPC/TPC/L2, GR/copy engines) that the runtime
  leaves in P0. REA/capture the full stock GP102 P0<->P8 RPC and register sequence (the
  existing fixture only has CLK_0e and CLK_0d 0b) and replay it in the park.
- Memory controller/PHY: the MCLK restore only replays SEQ3/SEQ4 to 405 MHz; stock P8 may
  also drop GDDR5X/MC low-power state, PHY drive or memory voltage. Compare the full stock
  P8 MCLK/low-power sequence and the per-channel INA3221 power.
- Other board blocks: check GPU fan PWM at idle (hwmon `pwm1=89` at 24 C while the VBIOS
  curve is 0% below 50 C), test
  without the `nvidia_rs_modeset`/`nvidia_rs_drm` modules, and check display/audio
  head state. Also verify whether stock's NVML `power.draw` at idle sums the same INA3221
  channels as the nvdriver PMGR sample (they match under load).
- Wake poll: the 50 Hz telemetry refresh was ruled out, but the 20 ms activity sampling
  still reads BAR0 status registers at 50 Hz; test a longer poll interval (or an
  interrupt/PMU-driven wake) to see whether it keeps an uncore power domain active.

## Follow-up: post-reboot deep-idle verification and idle-power investigation (2026-12-20) `[O]`

After the 2026-12-20 450 mV hang and reboot, the deep-idle build (`nvidia_rs.ko`
srcversion `12184891CF3E90C4FDE165C`) was re-verified end to end and the remaining
~8 W idle gap was investigated with small, measured experiments. Every sample below
is hwmon-only after a quiet wait (no `nvidia-smi` polling, which wakes the parked
runtime for ~5 s); temperatures stayed <= 43 C.

### Functional verification (wake, prefill, re-park)

| Step | Result |
|---|---|
| Idle before | GPC `139 MHz`, MCLK `405 MHz`, rail `693 mV`, `20.05-20.3 W`, `25 C`, note `4c4702c4 00043df0` |
| 600-token decode after >= 10 s idle | TTFT `0.624 s` (engine prompt read `569 ms` for 37 tokens incl. the P8->P0 wake), `600` tokens in `7776 ms` (`77.2 tok/s`, 373/431 drafts accepted), clocks `2100 MHz` / `5508 MHz`, power peak `275.9 W`, temp max `36 C`, note `4c4702c3 00001800` (6 ms sample gap -> `4c4702c1 00401a28`, wake target) |
| Fresh 32K prefill | `902.0 tok/s` (`32459` tokens in `35987 ms`), clocks `2025-2100 MHz` / `5508 MHz`, power max `416.0 W`, temp max `40 C` |
| Re-park | ~4-5 s after the request: `139 MHz` / `405 MHz` / `693 mV` / `19.7-20.2 W`, temp back to `26-27 C`, notes `4c4702c4 00043df0` + `4c4702c0 00401a28` |

No Xid, oops or quarantine. The wake path and the 20 ms poll were unchanged from the
measured park build.

### Clean unload from the deep idle state and persistent reinstall

CUDA context closed -> boost-owner release restored the boot baseline (`607 MHz` /
`405 MHz` / `693 mV` / `24.7 W`); unbind
of `0000:01:00.0` rc 0 and `rmmod` of `nvidia_rs_drm`, `nvidia_rs_modeset`,
`nvidia_rs_uvm_bridge`, `nvidia_rs_modeset_bridge`, `nvidia_rs` rc 0. The teardown
logged only the expected firmware-normalised request-word tolerance notes
`4c4702b0..02b3` (indices 9, 11, 13, 15, 17: readback `10200305` vs pre-PMU snapshot
`3020030c`, `02b3 = 1`, coefficient unchanged) and no teardown, quarantine or
retirement error. `modprobe` of the five modules with the normal options restored the
same srcversion; services restarted; a short request woke to `2100/5508 MHz` and
re-parked to `139/405 MHz`, `20.05 W` within 10 s.

### Idle-power experiments (target: stock's `11.87-12.40 W` at the same clocks)

| Experiment | Measurement | Conclusion |
|---|---|---|
| Baseline deep park | `20.05-20.3 W` (hwmon `power1_average`, 0.24 W quantisation) | reference |
| GPU fan PWM | `pwm1 = 89` (35%) at 25 C with the VBIOS curve; hwmon `pwm1` is read-only. A custom PMU curve (`gp10x_fan_curve=25:10,85:80`) and a reloaded VBIOS curve both drove `pwm1 = 255` (100%) at 25 C, unchanged at 43 C die; the fan tach registers (`0x00e720`/`0x00e728`) read 0. `pwm1 35%` vs `100%` power: `20.05` vs `20.29 W` (+0.24 W) | The GPU fan is not the ~8 W gap (delta <= 0.24 W). Stock's NVML reported `Fan Speed 0%` at idle; the VBIOS curve as evaluated by the PMU fan policy gives 35% on a boot load and 100% after reloads. Not power-relevant here; noted as a stock-parity fan behaviour difference |
| `nvidia_rs_drm` + `nvidia_rs_modeset` + bridge | `rmmod` while parked: `20.29 -> 20.29/20.05 W`; DRM state has no active CRTC (`crtc=(null)`, `fb=0`) | display/modeset costs nothing at idle |
| 20 ms activity poll | a temporary `idle_park_poll_ms` knob (20 / 100 / 500 / 0 paused / 1000 ms) measured `20.048-20.05 W` at every value, paused included | the 50 Hz BAR0 status poll does not keep the uncore awake. The knob was reverted and is not kept |
| Clock domains in P8 | one-shot park notes `4c4702c6..02cb`: GPC NAFLL `302000bd` (ndiv 11 = 139 MHz), XBAR `102002b5` (ndiv 43 = 544 MHz 1x = 1088 MHz 2x), SYS `102002b5`, NVD (`0x136658`) = `badf5040` (PRI error, unreadable). VBIOS P8 bounds: domain 4 `810..1296 MHz`, domain 7 `405..1080 MHz` | stock's P8 CLK_0b request fixture carries only GPC/XBAR/SYS, so adding domains 4/7 would not be a stock-parity step; their live clocks are not readable at `0x136658` (nvidia-smi's `1162 MHz` video clock is the `GpuFacts` compile-time default, not a live sample) |
| Power-sample basis | both drivers sum the 3 active INA3221 channels of the VBIOS ICCSENSE config (mask `0x07`); they agree under load; stock's P8 idle was measured `11.87-12.40 W` at `139 MHz`/`405 MHz`/`25 C` (2026-12-19 stock run, `nvidia-smi` P8) | superseded by the 2026-12-21 live measurement: stock `nvidia-smi power.draw` returns channel 0 of RM `0x2080a613`, not the 3-channel sum; stock's channel-0+channel-1 at P8 is ~15.8 W vs our 17.15 W hwmon sum, ~1.3 W residual (see final section) |

### Remaining gap and what it needs

The remaining ~8 W (20 W vs stock's 12 W at the same GPC/MCLK clocks and rail) is not the
fan, display/modeset, the activity poll or the power-sample basis. The parked state
still differs from stock's real P8 idle in the PMU P-state/VFE target and the
engine/partition/memory power state stock applies when the GPU idles at P8; the
existing GP102 mmiotrace only forced the memory clock (`nvidia-smi -lmc`), not a full
idle P8 transition, and stock's P8 logic rail is not exposed by NVML (the 450 mV rail
experiment that hung the card is forbidden without REA evidence). Closing the gap needs:

1. REA of the original 580.178.04 GP102 P0<->P8 transition in `nv-kernel.o_binary`:
   the PERF (`0x13`) P-state/VFE RPC, the CLK (`0x0d`) transition packet beyond the
   three FLL domains, and any engine/partition power-gating or memory low-power
   register writes the stock driver issues on a real idle P8 entry.
2. Or an approved mmiotrace capture of a full idle P8 transition (resident CUDA
   context, no `-lmc` forcing) to record the exact stock RPCs and register writes.
3. A way to read the stock P8 logic-rail voltage and the video/HAL domain clocks
   (`0x136658` is a PRI-error word on this board) before any voltage or extra-domain
   change could be attempted.

## Follow-up: GP102 clock-gating tables and PCIe Gen1 idle park (2026-12-20) `[A]`/`[O]`

The stock 580.178.04 GP102 GPU object applies its clock-gating tables in the per-engine
`PreInitLocked` routines that the signed runtime replaces with its own GR start, so the
parked GP102 ran with every BLCG/SLCG register at its reset value. Two static-REA pieces
close that and one more stock P8 behaviour:

- **GP102 clock-gating tables `[A]`.** Chip HAL `0x1e` (`_nv005980rm` / `_nv005982rm`,
  executed in a Unicorn harness) binds the GP102 GPU-object slots: `+740 = _nv030421rm`
  (`_nv030556rm` with the 18 BLCG descriptors at `.data` offset `0x45400`), `+748 =
  _nv030726rm` (`_nv030732rm` with the 21 SLCG descriptors at `.data` offset `0x46000`),
  `+750 = _nv030518rm` (the 18 `(table, engine descriptor)` pairs at `.rodata` offset
  `0x4ce0e60`; GV100's list is at `0x4ce0f00`) and `+5c8 = _nv030977rm` (the SLCG writer;
  the BLCG writer is `_nv030976rm`). The GP102 table values differ from GV100's in every
  Graphics table (`0x400000`..`0x400003`: e.g. `0x4041f0 = 0xc646`, the `0x419fd0..`
  rows) and carry engines GV100 does not list (`0x1c8000`, `0x1cc000`, `0x120000`,
  `0x20000`); the GV100 tables in `clock_gating_tables.rs` were being written on GP102.
  `tools/check_gpu_clock_gating_gp102_tables.py` reads the three descriptor arrays from
  the hash-pinned `580.178.04` object and checks every number in
  `src/nvidia/src/gpu/clock_gating_gp102_tables.rs` against them (`--write-tables`
  regenerates the file; `NV_RS_580_BINARY` selects the stock object when it is not at the
  default analysis path).
- **Loader `[A]`.** `clock_gating::Tables` now carries one chip's BLCG, SLCG and
  engine-descriptor arrays (`GV100_TABLES` unchanged, `GP102_TABLES` from the new file),
  with `*_in` entry points for the existing loaders. `gp102_clock_gating` runs the four
  Graphics tables and `0x13b000` exactly as `_nv033505rm` does, then loads every other
  GP102 BLCG and SLCG table except the two whose Falcons are already running (`0x10a000`
  PMU, `0x87000` SEC2), which stock loads before those Falcons start. The signed runtime
  calls it from `start_graphics` after `PMC_ENABLE = 0xffffffff` and before the channel
  stage; bring-up note `0x4c47_02d0` logs the executed status and `02d1`/`02d2` the
  readback of the Graphics BLCG register `0x4041f0` and the FB BLCG register `0x100d10`.
- **PCIe Gen1 park `[A]`/`[O]`.** Stock's P8 transition `_nv043038rm(a0, Lpwr, pstate, 2)`
  steps the OBJBIF link down to Gen1 through `_nv017496rm`/`_nv043048rm`/`_nv014039rm`.
  With `idle_pcie_gen=1`, `ClockHardware::park_pcie_gen` now does the same when the GP102
  park is entered and `restore_pcie_gen` restores the saved speed on wake, owner release
  and teardown (up to 3 attempts); notes `0x4c47_02cc` (park: `(before << 8) | after`) and
  `02cd` (restore: `(saved << 8) | after`) record it. The config-mirror retrain alone left
  the GP102 link at 8.0 GT/s; `step_idle_pcie_speed` now falls back to the PEX
  link-training command (`force_link_speed_with_pex`, the same path as the active-link
  override) when the retrain does not move the link.

Hardware evidence on the card with a resident CUDA context (`[O]`, hwmon only after 25 s quiet,
no `nvidia-smi` polling, temps 23-25 C, `idle_pcie_gen=1`):

| State | Core / MCLK | Rail | PCIe link | Board power | Notes |
|---|---:|---:|---|---:|---|
| Deep park before this change | 139 / 405 MHz | 693 mV | 8.0 GT/s | 19.3-19.6 W | reference |
| + PCIe Gen1 park | 139 / 405 MHz | 693 mV | 2.5 GT/s | 18.6-18.8 W | `02cc 00000301`, wake `02cd 00000303` |
| + GP102 clock gating | 139 / 405 MHz | 693 mV | 2.5 GT/s | 17.54-17.64 W | `02d0 0`, `02d1 4046`, `02d2 4042` |

The clock-gating build loaded and re-parked repeatedly (the reload logs show park `02cc
00000301` -> wake `02cd 00000303` -> re-park cycles), with no Xid, oops or quarantine.
The remaining ~5.6 W gap to stock's ~11.5-12.3 W is still the PMU P-state/VFE target,
the CLK `0x0d` packet fields beyond GPC/XBAR/SYS, memory low-power state and the P8 rail
(`V_rel(T)`); the next section's REA items remain open.

## Follow-up: stock P8 live capture and the V/F rail floor (2026-12-20) `[A]`/`[O]`

The remaining idle gap was investigated with static REA on stock 580.178.04 and a live
capture of stock 580.95.05 in the disposable test VM (same GTX 1080 Ti, VBIOS
86.02.39.00.9E, 24-25 C):

| Stock `580.95.05` P8 idle (resident CUDA context) | Value |
|---|---:|
| P-state / clocks | `P8`, `139 MHz` SM / `405 MHz` MCLK / `544 MHz` reported video (`SYS2CLK/2` in NVML's public-domain map) |
| PCIe link | `2.5 GT/s` (Gen1) |
| Board power (`nvidia-smi`, INA3221) | `10.57-11.10 W` |
| Logic rail (PTHERM VID period `0xa0`, duty `0x38`; VBIOS base `300 mV`, `6.25 mV`/step) | `650.0 mV` |
| Clock-gating readbacks `0x4041f0` / `0x100d10` / `0x407000` / `0x405bf0` | `0x4046` / `0x4042` / `0x4042` / `0x4044` (same as the nvdriver readback `02d1`/`02d2` and clock-gating load) |

Static REA of the stock P8 transition (`_nv050280rm` action list, `_nv043038rm`
OBJBIF/Lpwr, `_nv060790rm`/`_nv060793rm` VFE/voltage step, `_nv015018rm`/`_nv015019rm`
PERF `0x13` VFE target RPC, and the `_nv042751rm`/`_nv042845rm`/`_nv042912rm` LPWR
power-gating controllers) shows the stock P8 path combines the CLK `0x0b` transition
with a PERF/VFE target update and a display-clock/engine power state that our signed
runtime does not drive. The board's evaluated V/F points at runtime (PMU class-05
status, logged by the temporary diagnostic notes `4c4702d6`..`02e1`) are:

| Domain / clock | V/F point voltage |
|---|---:|
| GPC2CLK 278 MHz (139 MHz SM) | `450.0 mV` |
| GPC2CLK 1215 MHz (607 MHz SM) | `593.75 mV` |
| MCLK 405 MHz / 810 MHz | `568.75 mV` |
| Video 405 / 540 / 648 / 810 / 945 / 1080 / 1325 MHz | `562.5 / 568.75 / 575.0 / 637.5 / 662.5 / 693.75 / 787.5 mV` |

The boot/P8 baseline rail (`693.75 mV`) is exactly the video 1080 MHz V/F point, and
the stock P8 rail (`650.0 mV`) is below it: stock's P8 transition therefore also lowers
the display/video domain (or drives the PERF/VFE target) rather than only GPC/XBAR/SYS.
Attempting to add video/HAL domains to the CLK `0x0b` request was rejected by the PMU
with an unknown status (`0xffff`), and the earlier GPC-only 450 mV attempt hung the card
because it was below the memory/video V/F floor.

What was implemented here is the safe V/F guard only: `p8_min_operating_point` now takes
the evaluated PMU V/F status and computes the P8-minimum rail as the maximum V/F point
voltage of the parked master domains (GPC at the P8-min clock, MCLK 405 MHz, video
1080 MHz), refusing a rail above the boot baseline or below the computed maximum. On
this card the computed rail is `693.75 mV` (video 1080 MHz binds), so the park keeps the
boot rail; `enter_deep_idle` carries clocks and rail in one descending CLK_0b request,
verifies the VID/logic voltage when the rail changes, falls back to the verified
baseline in ascending order on failure, and the deep-idle restore path uses the
ascending baseline request and explicit rail verification. New notes: `02d3`/`02d4`
selected deep target/minimum rail (µV), `02d5` first deep park rail (µV). Unit test
`p8_minimum_rail_is_the_max_vf_voltage_of_the_parked_domains` covers the 650 mV
selection, the above-baseline refusal, missing V/F status and the already-at-minimum
case.

`[O]` Test VM validation (clean build, resident CUDA context): deep park `139 / 405 MHz`,
`693 mV`, `17.89 W`, `2.5 GT/s`; notes `02d5 000a95f6`, `02c4 00043df0`, `02cc 00000301`;
release `607 / 405 MHz`, `693 mV`, `19.67 W`, `8.0 GT/s`, note `02cd 00000303`; clean
unload rc 0, no Xid/oops. Test system restored afterwards: deep idle
`139 / 405 MHz`, `693 mV`, `17.79-18.13 W`, boost `2100 / 5508 MHz` Gen3 `375 W`.
With `idle_pcie_gen=1` set, the `~17.6 W` park survives reloads.

Remaining gap `[A]`: the ~5.6 W between our `~17.6 W` and stock's `~10.8-12.4 W` is the
stock P8 display-clock/PERF-VFE target and LPWR engine power-gating state, not the
clock-gating tables (which match stock's readbacks), PCIe (Gen1 matched), the fan,
display/modeset or the activity poll. Closing it needs the full stock P8 PERF `0x13`
VFE target request and the display-clock (`domain 7`) P8 transition decoded and replayed
under the same guarded fallback.

## Follow-up: no-owner deep idle and stock P8 video/PERF/LPWR REA (2026-12-21) `[A]`/`[O]`

The GP102 idle park now also applies when no CUDA boost owner is held. Stock idles the
card at P8 with or without an open CUDA context; before this change the runtime returned
to the 607 MHz P8 baseline (~19.9 W) after libcuda released its boost owner. Changes:

- `service_idle_park` runs the activity sampler and governor regardless of owner;
  `park_for_idle` parks from the baseline without a saved boosted point; `wake_from_idle`
  restores the baseline for a no-owner park and `raise` raises to the rated point when a
  boost demand arrives after that wake; `update_demand(None)` no longer resets the idle
  park when no boost demand was applied.
- Activity decode now uses `PMC_ENABLE` bit 12, `NV_PGRAPH_CUR_CTX` bit 31 and the
  graphics/engine busy bits (`thermal_power::gr_fallback_busy` semantics). On GP102 with
  no resident context `NV_PGRAPH_CUR_CTX`/`NV_PGRAPH_STATUS` read PRI-error words
  (`0xbadf5546`/`0xbadf1201`) and `PMC_ENABLE` has bit 12 clear; the old `GR_STATUS != 0`
  decode treated that as busy forever. The RM activity epoch is no longer consulted: an
  idle GPU still services telemetry polls (`RM_CONTROL 0x20808530`), which must not keep
  it out of the park.

`[O]` Test system (GTX 1080 Ti VBIOS 86.02.39.00.9E, `idle_pcie_gen=1`, resident CUDA
context, hwmon only, 24-25 C): held-context deep park `139 / 405 MHz`, `693 mV`,
`17.79-18.03 W`, Gen1; after boost-owner release the runtime re-parks at `139 / 405 MHz`,
`693 mV`, `17.79-18.13 W` (note `02c4 00043df0` with `02c0 00128a18`); a short CUDA
request woke it (`02c3 1`, `02c1 00128a18` then boost) and it re-parked; no Xid/oops.
Test VM (disposable): context-held park `139 / 405 MHz`, `693 mV`, `17.89 W`, wake to
`2100 / 5508 MHz`, `1050 mV` (`02c1 00401a28`), re-park, clean teardown.

Stock P8 video/PERF/LPWR REA `[A]`: the 650 mV rail cannot be reached by the CLK_0b rail
record alone. A temporary 650 mV floor in `p8_min_rail` was accepted by the PMU (the
FLLs reached 139/405 MHz), but the VID readback stayed at the 693.75 mV boot rail and
`verify_voltage` timed out (`02c5 00000065`), falling back to the baseline; the change was
reverted (no hang). The video 1080 MHz V/F point therefore clamps the rail until the
display/video domain or the PERF/VFE target is lowered. Stock 580.178.04 uses the CLK
`0x0d` `0x0b` client request built in `_nv020896rm` (client+0x74 mask, +0x50 frequency,
+0x5b flags) and rejects extra video/HAL entries (masks `0x40`/`0x10000`) with an
unknown status; its P8 path also carries PERF `0x13` client state (`_nv050769rm`, fn
`0x0f`), PERF/PMGR fn `0x0a` notifications (`_nv015018rm`/`_nv015019rm`), PMGR fn `0x05`
(`_nv051623rm`, async flags `0x02`, not supported by our transport) and the LPWR engine
power-gating controllers (`_nv042845rm`/`_nv042912rm`, `_nv042751rm`). Implementing those
needs the stock PERF client state object/payload and async PMU requests; the remaining
~6.5-7 W gap to stock's ~11 W is still the video/display domain clock, the PERF/VFE
target and LPWR power gating.

## Follow-up: stock P8 video/PERF/LPWR RPC probes on the signed runtime (2026-12-21) `[A]`/`[O]`

The remaining ~6.7 W gap (our `17.8-18.1 W` vs stock's `10.6-11.1 W` at the same
139/405 MHz / Gen1 clocks) was probed against the signed 580.178.04 PMU runtime in the
disposable test VM, using temporary bring-up notes only (all probe code reverted; no
functional change). The probes establish what the stock 580.178.04 P8 path does and
which parts of it the signed ucode accepts:

- **CLK `0x0d` fn `0x0b` extra domains `[A]`/`[O]`.** The three FLL entries used by the
  park (GPC2CLK `0x1000`, XBAR2CLK `0x4000`, SYS2CLK `0x8000`) are accepted, but every
  video/HAL variant is refused with `NV_ERR_GENERIC` (`0xffff`): masks `0x40` (video)
  and `0x10000` (HAL), flags byte `0/1/2/3`, descending/ascending/video-first entry
  order, kHz (`405000`/`810000`) and MHz (`405`/`810`) frequencies, and video-only,
  HAL-only or combined entries (15 candidates). Stock `_nv020896rm` likewise builds the
  CLK_0b packet only from the FLL clock clients; video/HAL are not settable through
  CLK_0b.
- **PERF/PMGR P-state notification RPCs `[A]`/`[O]`.** The stock functions are
  capability-gated on GP102 and not accepted by the signed ucode: PERF `0x13` fn `0x0f`
  (`_nv050769rm`, 0x114 bytes, HPQ sync), fn `0x11` getter (`_nv050941rm`, 0x60) and
  fn `0x10` (`_nv050606rm`, 0x10) return `NOT_SUPPORTED` (`0x56`); PMGR `0x18` fn `0x0a`
  (`_nv015018rm`, 0x20) returns `0x56`; PMGR `0x18` fn `0x05` (`_nv051623rm`, 0x18)
  returns raw status 1 (`0x56`) for client 0 and raw `0x12` (`0x57`) for clients 1..3
  with pstate 8 or 0.
- **PERF `0x13` fn `0x0a` accepted but does not move the VFE floor `[A]`/`[O]`.** Stock
  `_nv015019rm` builds 0xd4 bytes with a pstate byte at `+0x10` and 12-byte per-domain
  records from `+0x14`. The firmware accepts the request in sync LPQ form (flags byte 0
  instead of stock's async 3) with status `0` for seven payloads: pstate `8/7/0/255`
  and record sets at P8 actual kHz (`278000,1088000,405000,1088000,810000,600000,540000,
  405000,1000`), P8 nominal kHz, MHz scale, and zeros. Each was followed by the
  three-domain CLK_0b with rail `650000/650000` uV: the request returned status `0`, but
  the VID readback stayed duty `0x3f` / `693.75 mV` (`0x000a95f6`) every time and the
  park stayed at ~17.9 W. Fn `0x0a` is a notification only; it does not lower the VFE
  target or the rail.
- **LPWR engine gating requires its board-object load `[A]`/`[O]`.** Stock
  `_nv014039rm`/`_nv042918rm` -> `_nv042899rm` sends PMU unit `0x03` fn `0x09` (0x18
  bytes: config u32 at `+0x10`, engine u8 at `+0x14`) for engines 0..=0x14 with the
  config words from `_nv042845rm` (`0x53fc9fbe` GR, `0x400`, `0xedafe7e1`, `0x7fffdff`
  MS, `0xa03a3c1`, `0xf`, `0x72b40fe`, `0xe0b10d` MS DIFR CG, `0x3e00f`..`0x3fe00`
  video RPG, `0xf03980c1` MS FB/XBAR PG, `0x1ffe00f`..`0x1ffe100` video PG, `0x2da565e0`).
  Sending fn `0x09` to the signed runtime without stock's LPWR board-object load
  (`_nv042751rm` / `_nv042912rm` state) halted the PMU Falcon: the first call failed,
  every later transport call returned `Err(INVALID_STATE)` (`0x40`) and PMGR power
  sampling disappeared until the test VM module was reloaded. The test VM recovered with a
  clean reload and the host was unaffected; this is not a safe subset.
- **VM/host hygiene `[O]`.** All probes ran in a disposable test VM; the host never
  loaded a probe module. The test system was restored and verified on `127331f5`:
  deep park `139/405 MHz`, `693 mV`, `17.79-18.13 W`, boost `2100/5508 MHz`,
  `1050 mV`, `375 W`, no Xid/oops.

**Gates and host performance on `127331f5` `[O]`.** `cargo fmt --all -- --check`,
`cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`
(3830 passed), `sh tools/test_kernel_unit.sh` (405 passed), `make modules` (module gate
passed, stack 1016 B, IBT enforced) and `tools/check_gpu_clock_gating_gp102_tables.py`
with `NV_RS_580_BINARY` pointing at the 580.178.04 object all pass;
`sh tools/validate_all.sh --offline` reports 67 PASS / 2 pre-existing
FAIL (`ac_unplug_helpers`, `guest_build`) / 10 SKIP. Host performance after the 127331f5
park: 32k prefill `963.4 tok/s` (`44398` prompt tokens, `415 W` peak, `40 C`); 600-token
decode is prompt/draft-acceptance dependent: `60.5 tok/s` on a technical prompt
(drafts `243/390`), `74.8 tok/s` on a Rust prompt (`321/447`) and `73.3 tok/s` on a
Python prompt (`315/426`), all at `2100/5508 MHz` (`258 W` peak, `34 C`), re-parking to
`139/405 MHz`.

**Conclusion `[A]`.** None of the RPC-level shortcuts for the stock P8 video clock, the
650 mV VFE target, the PERF P-state target or LPWR gating is a safe subset on the signed
runtime: video/HAL CLK_0b entries are refused, the PERF/PMGR notification functions are
not supported on GP102, fn `0x0a` is a no-op for the VFE floor, and unit `0x03` fn
`0x09` needs the full LPWR load/init sequence. The ~6.7 W gap remains stock's LPWR
engine power-gating state plus the VFE/P-state target; closing it needs a dedicated
decode of the LPWR board-object load/init (`_nv042751rm`/`_nv042912rm` and their PMU
commands) and the video PLL clock-client host-register path.

## Follow-up: LPWR load/init and video clock-client REA (2026-12-21) `[A]`

The previous section's open items were decoded statically against the 580.178.04
and 580.95.05 `nv-kernel.o_binary` objects (Kuna decompile plus relocation-aware
objdump). No functional change: the decoded sequences need LPWR object state, async
PMU request submission and ClockManager clock-program state that the signed runtime
does not carry, so the deep park stays at `693.75 mV` / `17.8 W`.

**Material note `[A]`.** No stock P0->P8 mmiotrace or BAR0 trace survives; the
available trace file was an unrelated e1000e MMIO poll log. Everything below is
static REA of the two kernel objects plus the earlier test-VM probes.

### LPWR load/init sequence `[A]`

The LPWR class is `0x11_2230` (object `0x1230` bytes, owner metadata `_nv003037rm`
at `.rodata` `0x4dc52e0`; method table at `0x4dc5160`: `+0xf0` `_nv042751rm`
StateInit, `+0x100` `_nv043150rm`). `_nv043154rm` is PreInitLocked (calls the
`lpwr+0x11c0` child's slot `+0xb0`), `_nv043151rm` Load and `_nv043152rm` PostLoad.
The two table methods `_nv043058rm` and `_nv043062rm` (`.rodata` `0x4dc54b8` /
`0x4dc5668`) call `_nv043065rm(gpu, ctx, lpwr)`, which calls `_nv043068rm(gpu, lpwr)`
once `lpwr+0x262` is set (set by `_nv043150rm`). `_nv043068rm` is the PMU load/init:

- `_nv042751rm` -> `_nv021616rm` allocates the LPWR child (`lpwr+0x11c0`,
  `((long*)lpwr)[0x238]`), sets its engine mask `+0xe0 = 0x1ffff7` (engines
  0..=0x14 except 3), then calls `_nv042845rm` for every engine. `_nv042845rm`
  writes the per-engine defaults (`+0x10c=2`, `+0xe8=0x40b00ff`, `+0xec=3`,
  `+0x120/+0x128/+0xf0/+0xf8=0`, the per-engine config word at `+0x130` and the
  `RMLpwr*IdleThresholdUs` / `RmLpwrCtrl*Parameters` overrides) and the four group
  masks through `_nv042939rm` (`child+0x1820..0x182c`): group 0 `{0,1,2,0x14}` =
  `0x00100007`, group 1 `{4,6,7,0xa,0xb,0x10}` = `0x00010cd0`, group 2 `{5,8}` =
  `0x120`, group 3 `{0xc..0xf,0x11..0x13}` = `0xef000`. `_nv042921rm`/`_nv042922rm`
  -> `_nv014037rm` -> `_nv042940rm` then disable engines excluded by the LPWR
  property bytes (`lpwr+0x228..0x252`, `lpwr+0x24f`, `lpwr+0x250..0x252`), clearing
  the engine bit from `child+0xe0` and from all four group masks.
- `_nv043150rm` sets `lpwr+0x262 = 1`, then `_nv042970rm` -> `_nv042912rm` computes
  the per-engine mask at `child+engine*0x108+0x130` from the P-state/perf object
  (`gpu+0x22c8`), the VBIOS clock/P-state tables and ~20 `RmLpwr*` registry keys
  (the `_nv049786rm` reads), and `_nv042919rm`/`_nv042921rm` apply the initial
  enable state.
- `_nv043068rm` then sends, in order:
  1. `_nv043084rm`: PMU unit `0x06` fn `0x00`, async (`request[0]=2`), 0x28 bytes:
     `+0x10` u64 `(group1<<32)|group0` (`child+0x1820`), `+0x18` u64
     `(group3<<32)|group2` (`child+0x1828`), `+0x20` u32 `lpwr+0x2b0` (the arch word
     built in `_nv042751rm`: default `0x3ff`, `0x3f7` when `gpu+0x90e` or
     `gpu+0x4de2`, `lpwr+0x278` -> `&~0x10|0x100`, `!lpwr+0x27b` -> `&~0x200`, then
     the `RMLpwrArch` registry override), `+0x24` u16 `lpwr+0x2d0`, `+0x26` u8
     (`lpwr+0x11ac || perf+0x1b58+0x9b4`).
  2. `_nv043169rm` (only when `PMU+0x629 && !PMU+0x63b`): the conditional
     `_nv043096rm`..`_nv043112rm` telemetry/state queries on unit `0x06` fns
     `0x0b..0x12, 0x1f, 0x20, 0x21` and unit `0x03` fns `0x1f..0x22`.
  3. `_nv026818rm`/`_nv019275rm`/`_nv051312rm`/`_nv053233rm`/`_nv055314rm` for the
     LPWR child objects (`lpwr+0x11d8`, `+0x11d0`, `+0x11b8`, ...), and `_nv042777rm` ->
     `_nv042778rm` (unit `0x03` fn `0x16`, sync, `+0x10` u32) when
     `lpwr+0x1200 && lpwr+0x255`.
  4. `_nv042958rm` per enabled engine: `_nv042897rm` sends **unit `0x06` fn `0x13`**
     (sync `0x0600`, 0x28 bytes: `+0x20` u32 `child+engine*0x108+0x130`, `+0x24` u8
     engine); its reply sets `+0xe9 = 1`, `+0xe8`, `+0x15c`, `+0x160`, `+0xfc` and
     ANDs `+0x130`. Then `_nv042847rm`, `_nv042918rm` (unit `0x03` fn `0x09` when the
     mask changed), `_nv042842rm` for the per-engine 0x140-byte sub-configs, then
     `_nv042898rm` (**unit `0x06` fn `0x1b`**, sync, `+0x10` u32 engine; reply u32 ->
     `child+0x1e8+engine*0x108`) when `lpwr+0xdf` and the `lpwr[0x613]` bit, and
     `_nv042954rm` (**unit `0x06` fn `0x1a`**) at the end when `lpwr+0xde`.
  5. `_nv043087rm` (unit `0x03` fn `0x01`, async, `+0x10` u8 `lpwr+0x11ae`) when
     `lpwr+0x265`; `_nv043089rm` (unit `0x06` fn `0x21`, sync, `+0x10` u8,
     `+0x11` u8 1, `+0x14` u32 mask) when `lpwr+0x249`; `_nv043083rm` (**unit `0x06`
     fn `0x01`**, async, 0x38 bytes: `+0x10..0x13` = `lpwr+0x121c`/`+0x4e4`/`+0x4e8`,
     `+0x20..0x23` = `lpwr+0x121d`/`+0x4e6`/`+0x4e9`, `+0x30..0x36` =
     `child_11d8+0x18c`, `+0x24b`, `+0x24c`, `+0x24d`, `+0x282`, `+0x284`, `+0x27e`);
     `_nv014048rm(a0, lpwr, 1)` -> `_nv043085rm` (**unit `0x06` fn `0x02`**, async,
     `+0x10` u32 per-engine flag mask: `0x400/0x800/0x8000` for group 0,
     `0x10000/0x80/0x80000` for group 1/2, `0x10000` for the video group, plus
     `8`/`4`/`1` bits); `_nv042742rm` -> `_nv043078rm` (unit `0x1d` fn `0x0e`,
     sync `0x1d00`, 0x2c bytes) when `lpwr+0x242`; `_nv043082rm` (unit `0x06` fn `0x20`,
     sync getter -> `lpwr+0x2a4`) when `PMU+0x445`; `_nv043093rm` (unit `0x1d` fn
     `0x03`, async, `+0x10` u64 `lpwr+0x1144`) when `*(u32*)(lpwr+0x1144) != 0`.
- The engine-gating RPC itself, `_nv042899rm` (**unit `0x03` fn `0x09`**, sync
  `0x0300`, 0x18 bytes: `+0x10` u32 config mask, `+0x14` u8 engine), is only sent by
  `_nv042918rm`, and only for an engine whose `+0xe9` byte is set (by the unit `0x06`
  fn `0x13` reply above) and whose effective mask (the AND of `child+engine*0x108+0x130`,
  `_nv014036rm(a0)` and the seven masks at `+0x138..+0x150`) differs from the last
  sent value at `+0x134`. At P-state transitions `_nv014039rm` calls `_nv042918rm`
  with the per-P-state mask from `_nv042904rm(a0, child, engine, pstate)`, which reads
  the LPWR per-P-state tables (`lpwr+0x378/0x3d4/0x428/0x824/0x8b0/0x8b4/0x8b8/0x9f0/0xa2c/0xa68/0xaa4/0xd98`,
  constants `0x400` for engine 1, `0xa03a3c1` for engine 6, `0x2da565e0` for
  engine `0x14`), and sends unit `0x03` fn `0x00` (`_nv043086rm`, async, the
  `lpwr+0x1208` u16 pair) on non-first transitions.

The earlier VM probe sent unit `0x03` fn `0x09` directly; that bypassed the unit
`0x06` fn `0x00`/`0x01`/`0x02` load and the per-engine unit `0x06` fn `0x13` reply
that set `+0xe9`, which is why the PMU Falcon halted. The runtime (`gp107_pmu.rs`)
sends none of the unit `0x06`/`0x03`/`0x1d` load RPCs and has no LPWR object state,
and its transport refuses the async forms (`pmu_fbq.rs`: `match request[0] & 3`
returns `NOT_SUPPORTED` for 2 or 3), so stock's load sequence cannot be replayed as a
subset today.

### Video/clock-client path `[A]`

- **CLK `0x0d` fn `0x0b` (`_nv020896rm`) is FLL-only.** It walks the ClockManager
  clock-domain list and collects only domains whose `+0x30` state method is the
  `_nv020887rm` marker (relocation at `0x1fddfc`, `cmpq $imm,0x30(%rbx); je collect`),
  i.e. GPC2CLK/XBAR2CLK/SYS2CLK. Each 12-byte entry is `{u32 domain+0x74, u32
  domain+0x50 frequency, u8 domain+0x5b flags}`; the request is sync (`0x0d00`,
  0xd8 bytes) with the rail record at `+0xa8`. The video domain (slot 7, internal id
  `0x07`, API mask `0x40`) and HAL (slot 4, internal id `0x10`, mask `0x10000`) are
  not collected, which matches the earlier 15-variant CLK_0b `0xffff` probe.
- **Non-FLL clock clients use CLK `0x0d` fn `0x0c` (async).** `_nv020118rm` compares
  a requested clock (frequency + 8-byte constraint record + range) with the domain's
  current V/F point and the ClockManager match field (`+0x1eb4`); on mismatch it sets
  `domain+0x30 = _nv020897rm`. `_nv020897rm` sends **unit `0x0d` fn `0x0c`**, async
  (`0x0d02`, 0x1c bytes: `+0x10` u32 frequency, `+0x18` u8 caller argument; final
  `_nv052461rm` argument 1), and sets `+0x30` to `_nv020872rm` (failure) or
  `_nv020874rm` after the reply. Domains with a host PLL descriptor instead use `_nv020894rm`, which writes
  the domain's register table (`domain+0x68/0x70/0x98/0xa0`, `{register, value}`
  entries) with `_nv053912rm` and reads it back with `_nv053907rm` (BAR0 MMIO), then
  sets `+0x30` to `_nv020882rm`/`_nv020869rm`. `_nv020152rm` (ClockManager init)
  builds those tables and the 0x137xxx register list.
- **P-state transition action list (`_nv050280rm`).** Action 4 calls
  `_nv021137rm(gpu, ClockManager, transition+0xc14, 0, bit, char,
  transition+0x154c)`, which invokes ClockManager method `+0x208` with the 9-u32
  clock table (and `+0x1f8` for the VFE record); action 5/0xd calls
  `_nv014807rm`/`_nv014808rm` -> `_nv060790rm` (VFE client update); action 0x10 is
  `_nv043038rm(..., 2)` (PCIe Gen1); 0x0b is `_nv053303rm`; 0x0c is `_nv060804rm`.
- **VFE client update and P-state notifications.** `_nv060790rm` updates the VFE
  client records (`therm+0xb18 + client*0x10`, mask `+0xae4`), calls `_nv060793rm`
  -> `_nv060789rm`/`_nv060797rm` (max over enabled clients) and then
  `_nv050825rm`/`_nv050797rm`, which send **PERF `0x13` fn `0x0a`** (`_nv015019rm`,
  async `0x1303`, 0xd4 bytes: `+0x10` pstate byte from `_nv050315rm`'s state block,
  `+0x14` up to 12 12-byte records `{u32 freq, 0, u8}`) and **PMGR `0x18` fn `0x0a`**
  (`_nv015018rm`, async `0x1803`, 0x20 bytes). Both are gated on PMU object bytes
  `PMU+0x719`/`PMU+0x71a`; `_nv050769rm` (PERF fn `0x0f`, sync `0x1300`, 0x114
  bytes: `+0x10` client mask from `perf+0xa6c`, `+0x14..+0x33` per-client state
  bytes from `perf+0x3214 + client*0x860 + 1`) is gated on `PMU+0x76f`. The signed
  runtime does not model any of those PMU/perf capability fields, and the earlier
  probes saw PMGR fn `0x0a` return `0x56`, PERF fn `0x0f`/`0x11`/`0x10` return `0x56`,
  and sync PERF fn `0x0a` accepted with no VID change.
- **Firmware image difference `[A]`.** The GP107 PMU LS image descriptor in the
  580.178.04 object (`.rodata` offset `0x32038`) is decoded `0x49500` / stored
  `0x1ec50`; the 580.95.05 object has a different image at `0x312d8` (decoded
  `0x49200` / stored `0x1ea0d`, SEC2 `0x46600` vs `0x46700`). The stock P8 capture
  that measured `650.0 mV` ran 580.95.05's PMU ucode; the runtime loads the signed
  580.178.04 pack, so stock's PMU-side P8 capability flags and VFE target may not
  exist on this firmware even if the host-side load sequence were reproduced.

### Conclusion and missing evidence `[A]`

No safe subset is reconstructible from this decode. Closing the gap needs (1) the
full LPWR object state above (arch/group/per-engine masks and property bytes from
the GPU properties, VBIOS tables and `RmLpwr*` registry keys) and async PMU request
submission (`request[0]` bit 1 set) in the transport, (2) the ClockManager clock
program state and PLL register tables for the non-FLL video/HAL domains (CLK fn
`0x0c` or the `_nv020894rm` MMIO path), and (3) a stock 580.95.05 P0->P8 BAR0/PMU
trace and a readable video-domain clock (the GTX 1080 Ti reads `0x136658` as
`0xbadf5040`) to confirm what stock's P8 video frequency and VFE target actually
are. None of those is present; the park stays at `693.75 mV` / `17.8 W` and this
follow-up is docs-only.

## Follow-up: async PMU transport, CLK_0d 0x0c and LPWR load probes (2026-12-21) `[A]`/`[O]`

The async PMU request form of `_nv052461rm` is now implemented in
`pmu_fbq.rs`: `request[0] & 3` 2/3 posts the command and returns OK once the
doorbell store is issued (`_nv052441rm` with its sync argument clear); the
message loop retires the reply later (command head read, heap slot released,
firmware status recorded) without copying into the caller's buffer. Up to
four outstanding async requests are tracked in a compact table so the kernel
module keeps its 1016-byte stack and calls no memcpy. Callback form 1 still
returns `NO_CALLBACK`.

**Video clock client (`CLK 0x0d` fn `0x0c`) `[O]`.** The park now attempts the
non-FLL video clock request decoded from `_nv020897rm` (`0x0d02`, 0x1c bytes:
`+0x10` kHz frequency, `+0x18` transition byte) for the VBIOS P8 minimum
(405 MHz) before the descending CLK_0b, evaluates the V/F guard for the parked
video clock (MCLK 405 MHz binds at 568.75 mV) and checks the async reply
status through a read-only rail getter. In the disposable test VM the
signed 580.178.04 PMU answered **NOT_SUPPORTED** (reply status 1) to every
variant tried (405000 and 405 kHz, transition byte 0/1/7/0x10, async and sync
forms; notes `4c4702f0..02f7`), so the runtime restores the video clock and
enters the FLL-only fallback point (video at the P8 nominal, 693.75 mV),
logging `02e2`/`02e4` once and then using the fallback point directly
(`706a083e`). Test VM measurement after the change: `139 MHz / 405 MHz /
693 mV / 2.5 GT/s / 17.88 W`, no Xid/oops, clean reload; test system restored to
`139/405 MHz / 693 mV / 17.6-18.1 W / Gen1` after the test VM run.

**LPWR load probe `[A]`/`[O]`.** The decoded `_nv043068rm` load sequence was
probed in the test VM with temporary notes (`4c470300..0309`, probe code
reverted). Unit `0x06` fn `0x00` with the GP102 arch word `0x3f7` and the
default group masks (`0x00100007`, `0x00010cd0`, `0x120`, `0xef000`) is
accepted (async reply status 0; note `0300`) and the PMU stays healthy; unit
`0x06` fn `0x13` sync for engine 0 with mask `0x53fc9fbe` is accepted (status
0, reply mask echoed `0x53fc9fbe`, reply word `0x181`, notes `0302..0304`).
However, unit `0x06` fn `0x01` with zero fields halts the PMU (status 0x40
right after, test-VM reload/quarantine), and the arch word `0x3ff` combined
with fn `0x01` did the same. The fn `0x01` payload comes from LPWR property
fields (`lpwr+0x121c/0x4e4/0x4e8/0x121d/0x4e6/0x4e9`, plus the per-engine
`+0x138..+0x150` masks) that the runtime does not carry and that were not
found as static defaults in the decompiled writers; a wrong payload is unsafe
(it halts the Falcon). Closing the ~6 W gap therefore still needs the full
LPWR property state (arch/group/engine masks and the fn `0x01` fields) from
the stock GPU HAL/VBIOS property tables, or a readable stock P8 BAR0/PMU
trace; the park remains at the verified `17.6-18.1 W` P8-min FLL point.

## Follow-up: exact GP102 LPWR load state and VM replay (2026-12-21) `[A]`/`[O]`

The LPWR open items of the previous sections were closed with a Unicorn run of the
property initializer, a live debugger read of the stock 580.95.05 LPWR object and
PMU request stream, and a guarded replay against the signed 580.178.04 PMU in a
disposable test VM. All probe code was reverted; the park is unchanged.

**GP102 LPWR property initializer `[A]`.** Running `_nv005803rm` with chip HAL
`0x1e` (GP102) and RM HAL 2, on a marker-filled LPWR object, sets only engines
0 (GR) and 4 (MS) present: `lpwr+0x228=1` and `lpwr+0x22c=1`, while
`+0x229/0x22a/0x22b/0x22d/0x22e/0x22f/0x230/0x231/0x232/0x24f/0x250/0x251/0x252`
are all 0. It also sets `lpwr+0x244=1` (the `+0x11d8` child exists),
`lpwr+0x264=1` (so `lpwr+0x1229 = (lpwr+0x264 == 0) = 0`) and
`lpwr+0x27e/0x282/0x284/0x24b/0x24c/0x24d = 0`. `_nv005773rm` with the same chip
sets `child+0x18c = 0`. The resulting `child+0xe0` engine mask is therefore
`0x11`, not the constructor's `0x1ffff7`; `_nv014037rm`/`_nv042940rm` also clear
the disabled engines from all four group masks, leaving group0 `0x1`, group1
`0x10`, group2 `0`, group3 `0`.

**Stock LPWR object and fn `0x01` fields `[O]`.** A stock 580.95.05 first open
was traced in the test VM at the fn `0x01` sender
(`_nv042911rm`). At the breakpoint the LPWR object was:
`lpwr+0x121c=0`, `+0x4e4=0xffff`, `+0x4e8=0xff`, `+0x121d=0xff`,
`+0x4e6=0xffff`, `+0x4e9=0xff`; flags `+0x24b/0x24c/0x24d/0x282/0x284/0x27e = 0`;
`child+0x18c=0`, `lpwr+0x244=1`, `+0x264=1`, `+0x1229=0`, `+0x11ac=0`; and the
fn `0x00` fields `lpwr+0x2b0=0x1f9`, `+0x2d0=0x1f4` (500). The fn `0x01` payload
is exactly these six bytes/words plus seven zero flag bytes at `+0x30..0x36`
(the earlier zero/half-filled payloads and the `0x3f7`/`0x1000` fn `0x00` values
were wrong; the engine mask, group masks and `0x2b0`/`0x2d0` are what make the
signed PMU accept fn `0x01`).

**Stock PMU request stream `[O]`.** Breaking on the stock 580.95.05 submit
`_nv052259rm` during first open recorded the full LPWR sequence:
unit `0x06` fn `0x00` (40 bytes, group masks `1`/`0x10`, arch `0x1f9`, 500), fn
`0x14` (24 bytes, `200000`/`200000`), fn `0x15` (32 bytes,
`0x4650`/`0x01060f00`/`0xff000000`), fn `0x16` (36 bytes sync, one `1` at
`+0x20`), fn `0x19` (24 bytes sync, zeros); then per engine 0 and 4 fn `0x13`
(40 bytes, engine config `0x0124022c` and `0x000a6caf`), unit `0x03` fn `0x06`
(36 bytes async, engine, `0xd2f0`, `0x202fbf00`), unit `0x03` fn `0x09` (24
bytes, same config); then fn `0x01` (56 bytes, the fields above), fn `0x20` (28
bytes sync) and fn `0x02` (20 bytes async, flag mask `5`). Stock does not send
fn `0x02` until after the clock/voltage tables, and its first-open sequence
also contains unit `0x0e`/`0x0d` clock and voltage requests after fn `0x20`.

**Signed 580.178.04 replay `[O]`.** Replaying fn `0x00`/fn `0x13`/unit
`0x03` fn `0x06`/fn `0x09` for engines 0 and 4 (configs `0x0124022c` and
`0x000a6caf`), fn `0x01` with the exact fields, fn `0x20` and fn `0x02` with
mask `5` in the test VM gives reply status 0 for every request (notes
`4c470300`, `030c`, `030e`, `0310`, `0312`, `0301`, `030d`, `0304`). The deep
park still reaches `139 MHz / 405 MHz / 693 mV / 2.5 GT/s` with no Xid/oops.
Idle board power is **17.89 W**, identical to the previous FLL-only park: on
this card the LPWR engine configuration does not change the parked power by
itself. Adding the stock fn `0x14/0x15/0x16/0x19` state setup is not a safe
subset: sent from inside the park it makes the following CLK_0b transition
return `0x40` (note `02c5`), and sent during runtime table load it leaves the
VFE monitor unavailable (`0260 = 8`, `0233 = 0x40`), so those commands need
stock's full clock/monitor context. The remaining ~5.6 W gap to stock's
`10.6-11.1 W` is therefore not closed by LPWR engine gating; it stays with the
video/display domain and the P8 VFE/rail target.

**What remains.** The non-FLL video path is still the host-PLL path
(`_nv020894rm` -> `_nv053912rm`/`_nv053907rm` BAR0 writes) or a replayable
ClockManager P-state table (`_nv021137rm`), and the 650 mV rail needs the
video 405 MHz V/F point in the PMU's view. Those remain open; the production
park stays at the verified `17.6-18.1 W` P8-minimum FLL point.

## Follow-up: stock 580.95.05 P8 BAR0 comparison and the stock P8 divider/650 mV step (2026-12-21) `[A]`/`[O]`

> **Current behavior (2026-12-22).** The 650 mV host-divider park measured in
> this section came from a guard that evaluated the video domain at half its P8
> nominal clock. That assumption is retracted: the divider register `0x137270`
> is internal clock domain 8 while the VBIOS video V/F program is domain 7
> (`0x13726c`), the routing is not measurable here, and stock's 650 mV P8 also
> lowers video through the PMU/PERF VFE path the runtime does not carry.
> `p8_host_divider_operating_point` now evaluates the nominal video clock and
> refuses the 650 mV point on this board; deep idle stays at 693.75 mV and
> ~17.8 W. The measurements below are retained as historical evidence.

The stock P8 function comes from BAR0: a clean stock 580.95.05 P8 dump taken in a
disposable test VM (resident CUDA context, idle; `0..0x430000`, PTHERM VID period
`0xa0`, duty `0x38` = 650.0 mV) compared word-for-word with the same-range nvdriver
park dump.

**What stock's P8 state has `[O]`/`[A]`.**

- The three FLL requests match exactly (GPC `0x132a58 = 0x302000bd`, XBAR
  `0x136458` and SYS `0x136e58 = 0x102002b5`); the PLL/PLL-control block
  `0xe000..0xefff` is identical; the `0x8a0000..0x900000` region is identical.
- One host clock register changes between stock's 607 MHz baseline and its deep
  P8: `0x137270` `0x8710_0003` -> `0x8710_0006` (the divider of the
  `0x137180` source group; `_nv020462rm` maps clock-domain 8 to `0x137270`). Our
  park left the 607 MHz value in place. The `0x137180`/`0x1371c8`/`0x137270`/
  `0x1372c8` group is the only non-FLL clock domain stock moves in P8.
- Stock's P8 rail is not set by the CLK `0x0d` fn `0x0b` rail record alone: the
  stock P8 transition sends VOLT unit `0x0e` fn `0x05` then fn `0x02`
  (0xd8 bytes: `+0x10 = 1`, `+0x14 = count = 1`, record `{0, 650000, 650000}`),
  built by `_nv060973rm`/`_nv060974rm` from the transition `+0x154c` table
  (`_nv014808rm`, `_nv050280rm`). That layout is already what
  `LogicRail::voltage_request` builds; the park only carried the rail in the
  CLK_0b record and never sent the VOLT step, so the 650 mV rail was never
  applied (`verify_voltage` timed out at 693.75 mV in the earlier probe).
- The stock P8 transition also sends CLK unit `0x03` fn `0x12` (176 bytes,
  `_nv019182rm`) to commit pending per-domain clock state; it needs the stock
  ClockManager domain flags that the signed runtime does not carry.
- The six per-GPC NAFLL requests at `0x1e0258 + 0x400*i` read `0x10200615`
  (mode 1, 1215 MHz) in stock P8 and `0x302000bd` (mode 3, 139 MHz) in our park;
  writing mode 1 at 139 MHz in the test VM changed no power. The host-PLL source
  bits `0x137160`/`0x137168 = 0x10030000` and dividers `0x1371d0`/`0x1371d8 =
  0x87100202` that stock has while a context is open are part of the same
  ClockManager state.

**Implemented `[A]`/`[O]` (revised 2026-12-22).** `p8_host_divider_operating_point`
evaluates the V/F guard with the video domain at its **nominal** P8 clock and
selects the stock-measured 650 mV rail, refusing the point when the rail is
below the evaluated V/F floor or above the boot rail. The video domain is not
evaluated at an assumed half clock: the stock P8 divider write targets internal
clock domain 8 (`0x137270`; `_nv020462rm` maps 7 -> `0x13726c`, 8 -> `0x137270`)
while the VBIOS video V/F program is domain 7, and the physical routing cannot
be measured on this board (the NVD NAFLL word `0x136658` reads as a PRI error).
Stock's own 650 mV P8 is only reachable because its P8 transition also lowers
the video/display domain through the PMU/PERF VFE path the signed runtime does
not carry. On the GTX 1080 Ti the video 1080 MHz V/F point equals the boot rail
(693.75 mV), so the guard refuses the stock 650 mV divider point and the deep
park stays at 693.75 mV. The FLL-only fallback point (`p8_min_rail`) selects the
combined V/F floor when that floor fits below the boot rail, so the tested
fallback lowers the 693.75 mV baseline to 650 mV; when the floor exceeds the
boot rail it returns `NOT_SUPPORTED` instead of keeping the boot rail.
`enter_deep_idle` writes `0x137270` with readback verification, then applies the
rail with the VOLT `0x0e` fn `0x05`/`0x02` requests and verifies the VID duty;
any mismatch raises the rail back first and restores the nominal divider. Wake,
raise and teardown restore the nominal divider after the rail is back and before
the FLL raise. New notes `02e6`..`02e9` (the divider/rail pair is absent on this
board while the nominal-video guard refuses it). Unit test
`p8_host_divider_point_uses_the_nominal_video_floor_and_stock_rail` covers the
nominal-video floor, the stock rail, the refusal above the floor or the boot rail
and the fallback clamp. A future REA-verified video-clock path that proves the
divider lowers the video domain could re-enable the stock 650 mV step.

`[O]` Under the retired half-nominal evaluation (2026-12-21), a test VM measured
`139 MHz / 405 MHz`, VID duty `0x38` = 650.0 mV, stable **17.39 W** (was 17.89 W
at 693.75 mV), notes `02e6 87100006`, `02e7 0009eb10`, `02c4 00043df0`, `02d5
0009eb10`; a context wake logged `02e9 87100003`, raised and re-parked to
`02e6`/`02e7`; clean unload rc 0 with `02e9 87100003` and `01a8 3f`. Current
behavior refuses that rail on this board: deep idle is `139 / 405 MHz`,
**693.75 mV**, Gen1, ~17.8 W.

**Remaining gap `[A]`.** Stock's P8 park is 10.6-11.1 W at 650 mV. The other
stock-only host differences are the six per-GPC NAFLL requests, the host-PLL
source/divider bits, the CLK `0x03` fn `0x12` commit and the PMU/PERF VFE video
target; none is a safe subset without the stock ClockManager/PERF VFE state, and
the signed 580.178.04 PMU rejects the P-state notification RPCs. The remaining
idle-power gap therefore tracks the 580.95.05 PMU/ClockManager P8 state, not a
missing host clock register.

## Follow-up: full-BAR0 comparison, stock P8 payload decodes and the `power.draw` basis (2026-12-21) `[A]`/`[O]`

> The 650 mV / `0x137270` park states below are historical (see the note in the
> previous follow-up); the current nominal-video guard refuses that rail here.

The last idle-power follow-up asked three things: compare the full BAR0 of our park
against stock's P8 state, decode the remaining stock P8 RPC payloads, and check
whether stock's `nvidia-smi power.draw` and our hwmon `power1_average` measure the
same thing at idle. All three were done statically; the live VM check was cut short
by a host-side incident described at the end.

### Full-BAR0 comparison `[O]`/`[A]`

A full 16 MB BAR0 image of our deep park (`139 MHz` GPC / `405 MHz` MCLK / VID duty
`0x38` = 650 mV / `0x137270 = 0x87100006`, Gen1) was read with a read-only helper
module (two dumps 2 minutes apart were identical at the park registers). The stock
reference capture covers only `0..0x430000`. The 16 MB full capture is **not** a P8
dump: its FLL request words are `0x132a58 = 0x102007f5`, `0x136458 = 0x10200485`,
`0x136e58 = 0x10200435`, `0x1e0258 = 0x102007f5` (not the P8 `0x302000bd` /
`0x102002b5` / `0x10200615`), i.e. it was captured while the card was held at P2
(`2037/5103 MHz`); its `0x137270 = 0x87100006` and VID duty `0x38` are still at the
P8 values. A clean 16 MB stock P8 dump is still missing; the follow-up compares the
known implemented P8 transition registers directly (targeted reads, see below), because
a linear BAR0 sweep wedges the runtime even in a test VM.

Stock's own P2→P8 delta in `0..0x430000` (comparing the stock busy and P8 captures)
is small and exact:

- FLL requests: GPC `0x132a58` `0x10200305` → `0x302000bd` (mode 3, ndiv 11 =
  278 MHz GPC2CLK = 139 MHz SM); XBAR `0x136458` and SYS `0x136e58` `0x10200305`
  → `0x102002b5` (ndiv 43, 1088 MHz).
- Six per-GPC NAFLL requests `0x1e0258 + 0x400*i`: `0x10200305` → `0x10200615`
  (mode 1, 1215 MHz) — our park leaves `0x302000bd` (mode 3, 139 MHz) there;
  writing mode 1 in the test VM changed no power.
- Host divider `0x137270` `0x87100003` → `0x87100006` (clock-domain 8;
  `_nv020462rm` maps internal domain 8 to `0x137270`).
- Logic rail: VID period `0xa0`, duty `0x3f` → `0x38` (650.0 mV).
- Clock-gating entries `0x13cbe0 + 0x20*i`: `0` → `0x42` and `0x1ffffffe` → `0`
  (seven entries; our GP102 clock-gating tables already match).
- Everything else that differs is live status/counter/timer, PMU/Falcon image
  or GR context state, not a P8 clock/rail value.

Our park matches stock P8 on all of the transition values above (FLL requests,
`0x137270`, VID duty `0x38`, the `0x13cbe0` clock-gating entries and the
`0x4041f0`/`0x100d10` readbacks). Remaining `0..0x430000` differences are:

- the six per-GPC NAFLL words listed above;
- host-PLL source/divider registers `0x137160`/`0x137168` (`0x00030000` vs stock
  `0x10030000`), `0x1371c8` (`2` vs `0`), `0x1371d0`/`0x1371d8` (`0x87100001` vs
  `0x87100202`) — identical in stock's P2 and P8 dumps, so these are stock
  ClockManager init defaults, not a P8 transition;
- driver-init/PMU/GR/PRAMIN contents (Falcon images `0x100000..`, `0x140000..`,
  `0x1c8000..`, PRAMIN `0x700000..0x800000` = VRAM low memory where the two
  drivers allocate different structures).

Beyond `0x430000` the only stock image is the P2 busy dump, so differences there
cannot be attributed to P8 vs driver init. The stable blocks that differ are the
six GPC register windows `0x500000 + 0x8000*g`, the FBPA/memory windows
`0x900000 + 0x4000*i` (unicast), `0x980000 + 0x4000*i`, and the `0x9a0000` FBPA
broadcast (`0x9a0200` DRAM config, `0x9a0290..0x9a02a0` timing/config, e.g. stock
P2 `0x9a0290 = 0x15469838` / `0x9a029c = 0x2200314a` vs ours `0x040c170a` /
`0x2200194a`), plus GCC/TPC/PPC driver pointers. Whether these are GDDR5X
timings that follow the memory P-state or driver-init state is the open question
that needs targeted reads of the known implemented GPC/FBPA registers (not a full
BAR0 dump). Self-diff identified the volatile pages as `0x8000`, `0x84000`, `0x87000`, `0x10a000..0x10e000`,
`0x140000..0x154000`, `0x601000..0x624000` and PRAMIN `0x720000..0x800000`.

### Measurement basis: stock `power.draw` is one INA channel, not the board sum `[A]`

Static decode of `libnvidia-ml.so.580.95.05` shows what `nvidia-smi` reports:

- `nvmlDeviceGetPowerUsage` (`0x7eb60` → `0x7ea30`) calls an ops vtable slot +8
  with the 5-argument form `(obj, dev, 0, out, 0)`; the ops table with slot +8 =
  `0xfc820` (base `0x22d2e0`: slot 0 = the u64 getter `0xfe160`) calls `0xfb2b0`.
  `0xfb2b0` issues RM control `0x2080a613` with `params+4` = the channel mask from
  the `NVML_PWR_MONITOR_GET_INFO` (`0x2080a612`) reply at `+8`, then returns the
  **u32 at `params + 0x24 + ch*0x204`**, where `ch = PWR_MONITOR_GET_INFO reply
  byte +0x10` (0 for the stock/emulated reply; our synthetic info reply sets
  `+0x10 = 0x00` and `+0x11 = 0xff`). The `nvmlDeviceGetTotalEnergyConsumption`
  wrapper (`0x7ed40`) uses the 4-argument slot +0 form instead.
- Kernel side: 580.178.04 `_nv051683rm` and stock 580.95.05 `_nv051484rm` are
  the same 801-byte algorithm. `params+0x8` adds the per-channel powers only for
  bits set in the thermal object `+0xde0` mask; live stock P8 shows that mask is
  `0x1`, so `params+0x8` equals channel 0 (10,574 mW), **not** the sum of all
  populated channels (this corrects an earlier claim in this section). Each
  per-channel record at `params + 0x10 + ch*0x204` holds `{u32 power_mw, u32
  current_ma, u32 bus_voltage_uv, ...}` with a u64 mirror at record+0x14 =
  `params + 0x24 + ch*0x204`.
- Therefore `nvidia-smi` `power.draw` / "Instantaneous Power Draw" is **one
  channel's power** (channel 0), not the 3-channel sum at `params+0x8`. Under
  nvdriver, `pmgr_pwr_monitor_status_with_mw` writes the *total* at `+0x8`,
  `+0x10` and `+0x24`, so nvidia-smi under nvdriver shows the total; hwmon
  `power1_average` also sums the three active VBIOS INA3221 channels
  (`parse_pmgr_channel_status_mw` with mask `0x07`).
- Consequence: the quoted stock P8 `10.6-11.1 W` (nvidia-smi) and our
  `17.15 W` (hwmon) are not the same measurement basis. The earlier statement
  that both drivers sum the three channels for `power.draw` is refuted by the
  580.95.05 libnvidia-ml disassembly and confirmed live in the final section.
  `nvidia-smi -q -d POWER` reports "Average Power Draw: N/A" on this card, so
  nvidia-smi exposes no second field. Our synthetic `0x2080a612` reply is a
  fixed stub (mask `0x83` at `+8`, `1` at `+0xc`) while stock's real reply
  returns `mask = 0xcbb` with channel index 0 (`+0x10 = 0x00`, `+0x11 = 0xff`).

### Decoded P8 / LPWR / VFE payloads `[A]`

- **CLK unit `0x03` fn `0x12` (`_nv019182rm`, 412 B)** — the clock-domain commit.
  Gate: `gpu+0x2120` PMU object, `(pmu+0xb08)` object `+0x50` byte `+0x583 != 0`
  and `+0x48 == 0`, else `0xffff`. Scans the clock-domain count at obj `+0x19c`;
  for each domain passing `nv019178rm` and with pending flag bytes at
  `obj + 0x1a0 + idx*0x10 + 5` / `+6` set, sets byte `0x10+idx` (flag A) or
  `0x60+idx` (flag B) of a zeroed stack buffer and clears the flags. If any flag
  was set it sends a **sync, 0xb0-byte** request (header `0x0300`, byte 2 =
  `0x12`) through the PMU Falcon object (`*(gpu+0x2120)+0xf68`), 8th argument
  `*(gpu+0x22c8)+0x1229`; with no pending flag it returns `0x3f`. The two 0x50-byte
  domain bitmaps depend on the ClockManager state the signed runtime does not
  carry; the gate bytes are absent there too.
- **PERF unit `0x13` fn `0x0f` (`_nv050769rm`)** — gated on `*(pmu+0x76f)`;
  **sync, 0x114-byte** request (header `0x1300`, byte 2 = `0x0f`): `+0x10` =
  u32 client mask (object `+0x29b0`), `+0x14..+0x33` = one client state byte per
  set bit from object `+0x3215 + i*0x860` (updated from the caller record byte
  `record + 2*i + 37`). Signed 580.178.04 PMU returns `0x56` for
  fn `0x0f`/`0x10`/`0x11`.
- **PERF unit `0x13` fn `0x0a` (`_nv015019rm`)** — gated on `*(pmu+0x71a)`;
  **async, 0xd4-byte** request (header `0x1303`, byte 2 = `0x0a`): `+0x10` =
  pstate byte from the `nv050315` block (`+584`), `+0x14` = up to 12 12-byte
  records `{u32 freq, u32 0, u8 state}` from that block (`+8`). Accepted by the
  signed PMU in sync form as a notification; it does not move the VFE floor or
  VID.
- **PMGR unit `0x18` fn `0x0a` (`_nv015018rm`)** — gated on `*(pmu+0x719)`;
  **async, 0x20-byte** request (header `0x1803`, byte 2 = `0x0a`): `+0x10` =
  u32 from `nv060683rm`, `+0x14` = byte at `*(*(obj+0x380)+0x18c)`, `+0x15` = low
  byte of `obj+0x1bbc`, `+0x16` = byte from `nv050420rm`, `+0x18..` = per-domain
  u32 clock table (`obj+7112`, stride 90 u32). Returns `0x56` on the signed PMU.
- **VFE client update and stock rail/VFE selection** — `_nv060790rm` updates one
  of 10 VFE client records at `therm+0xb18+16*i` (enabled mask `+0xae0`, per
  client `{u8 id, u32 offset, u8 mode, u8 param, u32 value}`). `_nv060797rm`
  evaluates a client: mode 1 uses `record+0xc`, mode 2 queries a client callback;
  if the value is positive it adds `record+4 + therm+0xaec + therm+0xaf0+4*i`.
  `_nv060793rm` takes the max over enabled clients, applies it via `nv060803rm`,
  and `nv050825rm`/`nv050797rm` then send PERF fn `0x0a` / PMGR fn `0x0a` for
  client masks `0x3fc` / `0x3f0`.
- **VOLT unit `0x0e` fn `0x05` / `0x02` (`_nv060973rm` / `_nv060974rm`)** —
  validate and commit. Gates: PMU non-null, `*(pmu+0x9b7) != 0` (fn `0x05`) and
  `*(pmu+0x9b6) != 0` (fn `0x02`), `therm+0x152 != 0`, table non-null. Both build
  the **sync 0xd8-byte** request: header `0x0e00`, byte 2 = `0x05`/`0x02`,
  `+0x10` = u8 (`1` in P8), `+0x14` = table count, `+0x18..+0xd7` = 0xc0 bytes
  from table+4. The stock P8 capture payload is `+0x10 = 1`, count = 1, one
  12-byte record `{0, 650000, 650000}`. `_nv050280rm` calls `nv060973rm` before
  its action list; action 5 / `0xd` calls `_nv014808rm` → `nv060974rm(...,
  1, transition+0x154c)` and copies the 196-byte VFE table between `+0x194` and
  `+0x154c`. Our park sends the same VALID+SET pair from
  `LogicRail::voltage_request` and verifies 650 mV; only the *selection* of
  650 mV differs (stock's VFE client target vs our V/F-guard + stock constant).
- **ClockManager action 4 (`_nv021137rm` + `_nv050280rm`)** — action 4 calls
  `nv021137rm(gpu, CM, transition+0xc14, 0, bit, char, transition+0x154c)`.
  `transition+0xc14` holds a u32 count and 9-u32 (0x24-byte) entries: field 1 =
  value, field 2 = domain id, field 3 = frequency/target, field 5 = aux. It
  first calls CM vtable `+0x208(gpu, CM, table, vfe_table, 0, bit, char)`; then
  for each entry matching `nv020198rm(CM, scale)` fills a 20-byte record
  `{entry[1], scale, entry[3], entry[3], entry[5]}` and, for `field2 == 5`, a
  second record with type `0x10`; applies it with CM vtable `+0x1f8(..., 1)`;
  then `nv059579rm` + `nv031349rm(gpu, gpu+0x2330, 0, record, 0x30)`. `scale` is
  `0x1000` when `CM+0x7ef == 0`, else `1`. `_nv020462rm` maps internal domain
  ids to host divider registers (0/1/2 → `0x1371d0/4/8`, 7 → `0x13726c`, 8 →
  `0x137270`, 0xb/0xc → `0x13727c/80`, 0x10..0x17 → `0xe960..`, 0x18 → `0xeac4`,
  0x19 → `0xe9e4`, 0x20/0x21 → `0x137310`, 0x4f → `0x1372c8`; id 0xe calls a GPU
  vtable `+0x3b0` getter). `_nv014808rm` also
  requires `therm+0x358 != 0` and matches `transition+0x1613` to the action char.
- **LPWR unit `0x06` fn `0x14`/`0x15`/`0x16`/`0x19`** — all sent through
  `nv052461rm` on the PMU Falcon with 8th argument `*(gpu+0x22c8)+0x1229`:
  - fn `0x14` (`_nv053234rm`, async `0x0602`, 24 B): `+0x10` = u32 from
    `nv053229rm`, `+0x14` = u32 from `nv053248rm`; stock first-open capture
    `{200000, 200000}` (200 ms idle thresholds).
  - fn `0x15` (`_nv053244rm`, async `0x0602`, 32 B, per engine): `+0x10` = u16
    from `nv053237rm` (`0x4650` = 18000), `+0x14` = engine byte, `+0x15` = u16
    from `nv053246rm` (`0x060f`), `+0x17` = u8 from `nv053239rm` (`1`), `+0x18` =
    u8 from `nv053247rm` (`0`), `+0x19` = u8 from `nv053238rm` (`0`), `+0x1a` =
    u16 from the per-engine record `perf + 0x66c + 6*engine` (`0xff00`); stock
    capture for engine 0 is `0x4650, 0x01060f00, 0xff000000`.
  - fn `0x16` (`_nv053217rm`, sync `0x0600`, 36 B): `+0x20` = engine byte,
    `+0x21` = low byte of `*(u32*)(obj + 0x80 + engine*0x40)`; on success marks
    `obj + 0x40*engine + 0x74 = 1`; stock capture had `+0x20 = 1`, `+0x21 = 0`.
  - fn `0x19` (`_nv055306rm`, sync `0x0600`, 24 B): `+0x14` = engine byte; reply
    u32 at `+0x10` stored to caller `+0x50` and marks `+0x54 = 1`; stock capture
    is all zeros for engine 0.
  These are LPWR per-engine load/telemetry steps like the earlier fn
  `0x00`/`0x13`/`0x01`/`0x20`/`0x02` replay (status 0, no parked-power delta);
  they need the stock LPWR object state and were not separately replayed.

### Live full-BAR0 read quarantined the session `[O]`

The full 16 MB BAR0 read was executed on the live test system at 10:45–10:47
while nvdriver ran. At 10:50 hwmon `power1_average` returned ENODATA. At 11:00
a normal unbind of `0000:01:00.0` was attempted; the runtime worker teardown
failed at its first restore requests: the PMU transport returned `0xffff` on
the CLK_0b/VOLT restore (notes `4c4701b8 ffff`, `4c47026c 0100ffff`) →
`runtime worker teardown failed (-5); GPU session quarantined` → `GP107
retirement failed, reboot required before reuse or unload`. The module stayed
loaded and pinned (refcount 2), BAR0 `de000000-deffffff` remained reserved,
the device was left unbound and rebind probe fails with `BAR 0: can't reserve`
(`-16`). No VM was started. The host stayed healthy otherwise: tainted `12288`
(no new oops), no D-state tasks, GPU visible in `lspci` at D0/Gen3 x16.

**Lesson (procedure rule):** never read the full BAR0 of a live GPU while the
runtime is active — the BAR0 image includes PMU/Falcon and queue registers
(`0x10a000..0x10b000`) and the PRAMIN VRAM window (`0x700000..0x800000`). Read
only narrow, known implemented register ranges; do not take full BAR0 dumps even
in a disposable test VM (see the final update). The quarantined state is by design
not recoverable without a reboot (module refcount pin plus retained BAR mapping): do not try `rmmod -f`,
sysfs `remove`+`rescan`, or a helper-module BAR release. Later live test-VM
work showed the hazard is wider: linear sweeps of the 16 MB BAR0 generate
thousands of NVRM Xid 56 PRI errors from unimplemented offsets and wedge the
driver even in a test VM (see the final update). Never linear-sweep BAR0
anywhere; read only known implemented offsets, and skip
`0x10a000..0x10e000` and PRAMIN `0x700000..0x800000`.

**Recovery:** a reboot was required to clear the quarantined state. After the
reboot the test system was verified: hwmon name `nvdriver`, `139 / 405 MHz`,
~17.1 W (then-current 650 mV park), `nvidia-smi` 375 W. Then, before any further idle-power work: (1) in
the test VM, read the known implemented GPC `0x500000` and FBPA `0x900000` /
`0x9a0000` P8 registers from stock 580.95.05 (quiet, no nvidia-smi in the 30 s
before the reads) and compare them with ours; (2) measure both drivers on a
like-for-like idle basis
(stock per-channel records vs our three-channel hwmon sum; the earlier
`params+0x8` sum option is superseded by the 2026-12-21 measurement below,
which shows `params+0x8` is channel 0 only)
to see how much of the old ~6 W gap was the single-channel `power.draw` basis.

## Update: live common-basis idle power and targeted stock P8 register comparison (2026-12-21) `[O]`/`[A]`

After the reboot the test system was re-verified (nvdriver at `139/405 MHz`,
`650 mV`, Gen1, `17.16 W`, no Xid/oops) and the follow-up measurements were
taken in a disposable test VM with the same resident CUDA context, stock
`580.95.05` userspace, at least 15 s quiet, and a tiny `LD_PRELOAD` shim around
`nvidia-smi` that dumps the `0x2080a612` / `0x2080a613` RM parameter buffers.

### Stock `0x2080a613` layout and the live `power.draw` basis `[O]`

- A live GET_STATUS reply at stock P8 (mask `0xcbb`, 32 records at
  `params + 0x10 + ch*0x204`) shows each populated record as `{u32 power_mw,
  u32 current_ma, u32 bus_voltage_uv, ...}` with a u64 mirror of the first
  fields at record `+0x14`. `params+0x8` equals **channel 0 only** (`10,574 mW`
  in the P8 sample), not the sum of all channels: kernel
  `_nv051683rm`/stock `_nv051484rm` adds the record powers only for bits set in
  the thermal object `+0xde0` mask, and on this card that mask is `0x1`. The
  earlier statement that `params+0x8` is the sum is refuted.
- `nvidia-smi --query-gpu=power.draw` returns `params + 0x24 + ch*0x204` with
  channel index `PWR_MONITOR_GET_INFO` reply byte `+0x10` = 0, i.e. the
  channel-0 record (10.57-10.77 W at P8), while our hwmon `power1_average` sums
  the three active VBIOS ICCSENSE INA3221 channels (mask `0x07`;
  `16.92-17.16 W` in the test VM / `17.16 W` on the test system at P8).
- Stock 580.95.05 exposes **no** `/sys/class/hwmon` node in the test VM (the
  test VM's only hwmon node under nvdriver is `name=nvdriver`), so its only
  userspace power field is the single-channel NVML value.

Per-channel stock P8 records (resident CUDA context, `139/405 MHz`, `650 mV`,
23-26 C; all values W):

| Stock P8 sample | ch0 | ch1 | ch3 | ch4 | ch5 | ch7 | ch10 | ch11 | `params+8` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| before the recovery reset (card initialized via nvdriver cold POST; all 7 clock-gating entries `0x42`) | 10.57 | 5.22 | 3.86 | 0.72 | 5.31 | 5.35 | 2.24 (0.650 V) | 2.24 (0.650 V) | 10.57 |
| after a PCIe bus reset, pure stock initialization (clock-gating entries 0/1 unreadable `0xbadf1301`) | 17.85 | 9.20 | 6.55 | 3.62 | 7.00 | 8.64 | 2.35 (0.650 V) | 2.35 (0.650 V) | 17.85 |

Record 2 is zero; the 12 V records also carry current in mA and voltage in uV
(e.g. `12.057 V * 0.877 A = 10.57 W` for ch0). `nvidia-smi -q -d POWER` still
reports "Average Power Draw: N/A"; no other power field exists on this card.

**Like-for-like conclusion `[O]`.** On the common state (same clocks, `650 mV`,
all clock-gating entries applied), stock's channel 0 is 10.6 W while stock's
own channel-0+channel-1 records are 15.8 W (channel 2 is zero) and our hwmon
sum is 17.15 W. The old "~6 W gap" was therefore mostly the single-channel
`power.draw` basis: the real residual on this basis is about 1.3 W (and after a
bus reset pure stock's channel 0 alone reads 17.85 W, higher than our entire
3-channel sum, because its clock-gating entries 0/1 are not
programmed/readable). No safe subset of the recorded PERF/VFE/LPWR payloads
was implemented; the parked register state already matches stock P8 (below),
so no power-relevant code gap remains to close on that historical build
(measured before the later boost/teardown rework described below).

### Targeted stock P8 vs nvdriver park register comparison `[O]`

Linear BAR0 sweeps are not safe even in a test VM: reading unimplemented
offsets raises NVRM Xid 56 (`CMDRc ... badf...`) at >1,000 lines and put
`nvidia-smi` into D state. The comparison therefore reads only implemented
offsets with a test-VM helper (no Xid generated, helper removed afterwards).
Stock P8 (resident CUDA context) and our park agree exactly on:
VID period `0x20340 = 0xa0` / duty `0x20344 = 0x38` (650 mV); GPC FLL
`0x132a58 = 0x302000bd`; XBAR `0x136458` and SYS `0x136e58 = 0x102002b5`; the
six per-GPC NAFLL `0x1e0258+0x400*i = 0x302000bd`; host divider
`0x137270 = 0x87100006`; host PLLs `0x137160/0x137168 = 0x10030000`,
`0x1371c8 = 0`, `0x1371d0/0x1371d8 = 0x87100202`; clock-gating entries
`0x13cbe0..0x13cca0 = 0x42 / 0` (all seven in our park; stock's post-reset run
cannot read entries 0/1); GR/FB readbacks `0x4041f0 = 0x4046`,
`0x100d10 = 0x4042`; FBPA `0x9a0200 = 0x028f9802`,
`0x9a0290 = 0x040c170a`, `0x9a029c = 0x2200194a`; GPC/FBPA bases
`0x500000 = 0x8780029f`, `0x900000 = 0x980000 = 0x43`. The earlier "stock P8"
values `0x10200615` for NAFLL and `0x15469838` for `0x9a0290` were
P2/transition-state observations (stock P2 reads `0x15469838` /
`0x2200314a`); the true P8 state matches our park. The only surviving value
difference is the six NAFLL requests when stock transitions down from a higher
P-state (mode 1 / 1215 MHz, tested in the test VM: no power change); if stock
starts already in P8 it reads `0x302000bd` like ours.

### BAR0 read hazard and recovery `[O]`

A full 16 MB BAR0 sweep in a test VM did not halt the PMU through the Falcon
window alone: the arbitrary invalid offsets generated Xid 56 PRI errors and
wedged stock's runtime (RmInitAdapter `0x22:0x40:884` afterwards; nvdriver's
cold POST then failed `44490004 0000ffff` with the PMU Falcon halted and
`0x10a3c4 = 0x07`). A VM restart does not reset the GPU, so the test VM could
not be recovered by module reload alone. Recovery required a real PCIe bus
reset; the clean card then initialized under stock or cold-POSTed under nvdriver
(`44490004 00000000`) and the test system was restored (`139/405 MHz`, then-current `650 mV` park,
Gen1, `17.16 W`, no Xid/boot quarantine). Procedure rule: never linear-sweep
BAR0, even in a test VM; read only known implemented registers, and skip
`0x10a000..0x10e000` and PRAMIN `0x700000..0x800000`.
