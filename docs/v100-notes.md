# Tesla V100 (Volta `GV100`) — Plain-English Notes, Production Runs & Performance

This page summarizes what works today on **Tesla V100** (`SXM2`, `SXM3`, `PCIe 16GB/32GB`, `V100S`) and sibling **Volta `GV100`** cards (**Quadro GV100 32GB**, **CMP 100-210**), how `nvidia_rs.ko` compares head-to-head against NVIDIA's proprietary **580.178.04** driver, what built-in unlocks and power/clock controls it ships, and what was verified on bare-metal 4× and 8× V100 servers.

For raw parity tables and disassembly notes, see [docs/PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md#verified-workloads--subsystem-parity-gv100-tesla-v100). Some newer power-management, VBIOS V/F (`1530 MHz` + P8 idle), NVLink CE topology, and multi-replica TSG preemption improvements live in open pull requests ([#1196](https://github.com/nvdriver/nvdriver/pull/1196) and [#1216](https://github.com/nvdriver/nvdriver/pull/1216)) and are explicitly labeled below.

---

## Performance vs. NVIDIA's Official Driver (Tesla V100-SXM2-32GB)

All paired single-GPU and 2-GPU comparisons below ran on the **exact same physical Tesla V100-SXM2-32GB** hardware (`0000:b2/b3:00.0`) inside identical disposable Linux VFIO VMs, comparing `nvidia_rs.ko` against stock NVIDIA `580.178.04`:

| Benchmark | Proprietary `580.178.04` (`877.5 MHz` HBM2) | `nvdriver` (`1107 MHz` HBM2) | Delta vs. Proprietary |
|---|---:|---:|---:|
| **PyTorch STREAM Triad** (768 MiB) | `821.85 GB/s` | **`1,041.72 GB/s`** *(>1 TB/s!)* | **+26.8%** |
| **HBM2 D2D Copy** (512 MiB) | `819.01 GB/s` | **`1,013.65–1,018.28 GB/s`** | **+23.8% to +24.3%** |
| **FP16 Tensor Core GEMM** (`8192³`) | `97.69 TFLOPS` | **`107.17 TFLOPS`** *(master)* / **`110.83 TFLOPS`** *(PRs #1196/#1216 `1530 MHz` V/F)* | **+9.7% to +13.5%** |
| **FP32 GEMM** (`8192³`) | `14.18 TFLOPS` | **`14.37 TFLOPS`** | **+1.3%** |
| **Memory-Bound LayerNorm + GELU** | `2.612 ms` | **`2.126 ms`** | **1.23× faster (-18.6%)** |
| **`llama.cpp` Prompt Eval (`pp512`)** | `31,067 tok/s` | **`34,884–35,162 tok/s`** | **+12.3% to +13.2%** |
| **Transformer Layer Fwd + Bwd** | `13.245 ms` | **`12.789–12.885 ms`** | **+2.7% to +3.6% faster** |
| **CUDA Graph 50-op Replay** | `76.17 µs` | **`80.20 µs`** | **95.0% parity** |
| **PCIe Pinned H2D / D2H** (256 MiB) | `12.39 / 13.16 GB/s` | **`12.40 / 13.16 GB/s`** | **100% parity** |
| **2-GPU / 4-GPU NVLink 2.0 `NV2`** | `48.1 / 94.0 GB/s` *(unidir/bidir)* | **`48.22–48.49 / 96.43–96.98 GB/s`** *(25.781 Gbps)* | **100%–103% parity** |
| **Idle Power (1-GPU SXM2, Auto P8)** | `42.0 W` *(P8 `644 mV`)* | **`25.83 W`** *(P8 `300 MHz / 650 mV`, PR #1216)* | **-16.2 W (-38.5%)** |

---

## What Has Been Verified on Physical Multi-GPU Servers

### 1. Bare-Metal 8× Tesla V100-SXM2-32GB (256 GiB VRAM, `master`)
- **77/77 CUDA Parity Suite (`0` diffs):** cuBLAS, cuBLASLt, cuFFT 1D/2D, cuRAND, cuSPARSE, cuSOLVER, NVRTC, VMM, CUDA Graphs, Streams, Events, IPC, Managed Memory, Multi-Process, and Multi-Context — verified with both the built-in Rust UVM engine and stock `nvidia-uvm.ko` (via `76/76` exact 580.178.04 `CONFIG_MODVERSIONS` symbols + 5 R620 extensions).
- **8-GPU Aggregate Compute & Memory:**
  - **`8,334.1 GB/s` (`8.33 TB/s`)** aggregate HBM2 STREAM Triad at `1107 MHz` (`1,041.3–1,041.9 GB/s` per GPU).
  - **`776.14 TFLOPS` FP16 / `103.44 TFLOPS` FP32** simultaneous `8192³` GEMM across all 8 GPUs (`1290 MHz`; `106.8–110.8 TFLOPS`/GPU at `1425–1530 MHz`).
  - **`59.71 GB/s` BusBW** on 8-GPU PyTorch/NCCL `AllReduce` (`max_err = 0.0`) and **`497,072 tok/s`** (`275.4 TFLOPS` effective, `0.0e+00` weight parity) on 8-GPU PyTorch DDP Transformer training.
  - **`30,169.8 tok/s` `pp512` / `492.28 tok/s` `tg128`** on 8-GPU layer-split `llama.cpp` across 256 GiB VRAM.
- **Video, Power Management & Fault Recovery:**
  - Bit-identical **H.264 & HEVC NVENC + NVDEC** (`0` diffs via unmodified `libnvidia-encode.so` and `libnvcuvid.so`).
  - Full **S3/S4 suspend/resume**, **RTD3**, mid-kernel **`SIGKILL`** recovery, automatic **Xid 31 MMU fault + GR reset RC recovery**, and clean `insmod`/`rmmod` cycles.
  - **`2,096 / 2,096` (100.0%)** 580.178.04 RM controls wired (`119/119` Unicorn binary oracles, `0` open gaps against stock `620.73.04` capture), **184 / 192 (95.8%)** first-open engine callbacks, plus full `nvidia-smi -q`, live `nvidia-smi -pl` power limits, and `/sys/class/hwmon` sensors.

### 2. Bare-Metal 4× Tesla V100-SXM2-16GB Production Workloads (PRs [#1196](https://github.com/nvdriver/nvdriver/pull/1196) & [#1216](https://github.com/nvdriver/nvdriver/pull/1216))
- **Dynamic PMU V/F Scaling (`1530 MHz` Boost + Automatic P8 Idle):**
  - Reads each card's own **VBIOS V/F & voltage-limit tables** (supporting SXM2/PCIe 16 GB & 32 GB, Quadro GV100, and weak silicon bins without hardcoded curves).
  - Runs a live **5 Hz PMU power-cap governor** (smoothly clamping sustained full-load bursts right at the 300 W SXM2 TDP cap via live voltage/frequency stepping) and **thermal clock tiering** (smoothly stepping down clocks under sustained `79–83 °C` load and ramping back up as cards cool).
  - Automatically drops idle GPUs to **P8 (`300 MHz`, `650 mV`)**, settling at `42.9–44.8 W` per card on bare-metal 4-GPU SXM2 (`25.83 W` on single-GPU VFIO) and waking cleanly back to P0 on load.
- **Sustained Multi-Replica LLM Inference (12× `llama-server` TranslateGemma 4B):**
  - Verified live across all 4× V100-SXM2-16GB with **3 concurrent `llama-server` replicas per GPU** (`15,246 MiB` VRAM/GPU, `92–94%` sustained utilization, `190–243 W`).
  - Fixed a real-world multi-replica TSG preemption stall by allocating 16 KiB GV100 **fault method buffers inside the hidden BAR2 aperture** (with BAR2 flush + `INVALIDATE_BAR` TLB invalidation) and moving polling work onto `system_unbound_wq`, achieving zero MMU faults, zero `PGR_INTR` stalls, zero ECC errors, and clean idle return to P8 `300 MHz` on completion.
- **Sustained 4-GPU Concurrent Audio/AI Pipeline (`faster_whisper` + PyTorch Applio RVC):**
  - Verified live across all 4× V100-SXM2-16GB running parallel CTranslate2 `faster_whisper` + resident PyTorch Applio RVC workers pushing `97–98%` GPU utilization and `300 W` TDP cap with smooth live power/thermal clock stepping (`1200–1425 MHz`), zero faults, and zero `D`-state stalls.
- **NVLink 2.0 Full Throughput & PGRAPH/DMA Hardening:**
  - Exact 580.178.04 `PCE2LCE` mapping, `INITPLL=0x20`, MINION equalization, MIF credits, and live CE topology switching (`48.22 GB/s` unidir / `96.43 GB/s` bidir across 24/24 links).
  - Active **PGRAPH HWW / SM ECC** interrupt servicing, fail-closed DMA abandonment quarantine on hot-unplug, and headless KMS guard.

---

## Built-in Unlocks & Useful V100 Module Parameters

- **Opt-in HBM2 Clock Unlock (`v100_hbm_ndiv=82`):** Unlocks `1107 MHz` HBM2 (V100S factory spec, **+26.2% memory bandwidth**, `>1 TB/s` per card), runtime-writable (`0644`), with automatic rollback on error and clean restore on unload. Defaults to stock `877.5 MHz` (`v100_hbm_ndiv=0`) for safety across all silicon bins; intermediate steps `78` (`1053 MHz`) and `80` (`1080 MHz`) are also available.
- **Live PMU V/F, Power-Cap & P8 Idle (`v100_pmu_volt=1` default-on in PR [#1216](https://github.com/nvdriver/nvdriver/pull/1216)):** Automatic VBIOS-driven V/F scaling (on boards with hardware BAR0 I2C INA3221 telemetry), 5 Hz power-cap governor (using INA3221 or PMU power samples when no INA3221 is present), `nvidia-smi -pl` runtime power-limit control, and P8 idle downclocking (`300 MHz / 650 mV` with active V/F scaling; P8 clock downscaling still works without an INA3221, while the P8 idle voltage drop requires active PMU VOLT). Forcing PMU board-power polling with `v100_pmu_power=1` disables automatic VOLT scaling even when an INA3221 is present (explicit `v100_p0_volt_uv` overrides remain available).
- **CUDA 13 Compatibility (`volta-forever`):** `./install.sh` automatically installs pinned [`volta-forever`](https://github.com/nbald/volta-forever) on Volta `GV100` GPUs so modern CUDA 13 toolkits continue working seamlessly on `sm_70` (opt out with `SKIP_VOLTA_FOREVER=1`).
- **No Artificial Datacenter Locks:** Zero-reboot ECC toggle (`disable_ecc=1`), unprivileged hardware profiling (`unpriv_profiling=1` for non-root `ncu`/`nsys`/CUPTI), PCIe/Dynamic BAR1 P2P, Resizable BAR1, native `dma-buf` / `P2PDMA` / GPUDirect RDMA, and unrestricted NVENC sessions.

Example `/etc/modprobe.d/nvdriver.conf` for a V100 compute server:

```text
options nvidia_rs pci_target=* runtime_engines=1 v100_hbm_ndiv=82
```

---

## Sibling `GV100` Cards & Remaining Items

- **Quadro GV100 32GB (`10de:1dba`):** Verified live across **6× physical Quadro GV100 32GB** alongside 2× Tesla V100-PCIe-16GB (8/8 GPUs simultaneously): VGA class `0x030000`, display-aware VRAM placement, `PDISP` preserve, NVDEC VPR scrub via fuse `0x2167c`, 256 MiB BAR1 partial PDE0, NVLink 2.0, `nvidia-smi`, `hwmon`, CUDA SAXPY + 27.46 GiB full-VRAM sweeps, and clean `rmmod`/reload.
- **CMP 100-210 (`10de:1df4`):** Unlocked in `CMP_UNLOCK_PRODUCTS`, verified live with HBM2 unlock and `96.8 TFLOPS` FP16 GEMM ([#399](https://github.com/nvdriver/nvdriver/issues/399)); `0x1d84` WPR1 unload remains open ([#558](https://github.com/nvdriver/nvdriver/issues/558)).
- **Remaining non-compute items on `GV100`:**
  - Full **Vulkan / OpenGL 3D** and **desktop Wayland/KMS display scanout** on display-equipped `GV100` cards (Quadro GV100 / TITAN V, [#994](https://github.com/nvdriver/nvdriver/issues/994)) remain pending; headless compute, CUDA, NVLink, and NVENC/NVDEC are unaffected.
  - **Pre-GSP display RM fail-closed boundary (`display_fuse`):** Admitting Volta display RM objects (`0x0073`, `0xc370`, `0xc371`, `0xc372`, `0xc373`, and NvDisplay channels) requires a confirmed non-fused `NV_FUSE_STATUS_OPT_DISPLAY` snapshot (`display_fuse == Some(fuse)` with `fuse.display_present()`). When no attach snapshot has completed yet (`None`) or a PRI-fault word was read, RM admission fails closed with `NV_ERR_NOT_SUPPORTED` so headless Tesla V100 never admits display objects.
  - **TITAN V (`10de:1d81`)** physical silicon validation remains pending.

---

## Accepted Fail-Closed Boundaries

- **Dynamic BAR1 NVKMS/GEM lease retention across runtime teardown (PR [#1272](https://github.com/nvdriver/nvdriver/pull/1272)):** On 256 MiB BAR1 `GV100` SKUs (`10de:1dba` Quadro GV100, `10de:1d81` TITAN V), GPU-wide dynamic BAR1 revocation during runtime park/teardown (`kms_revoke_dyn_bar1` / `deactivate_runtime`) immediately disables CPU PTE faults and zaps all userspace VMAs and PRIME fence mappings, while any still-referenced GEM/NVKMS buffer retains its `bar1_cookie` lease until final buffer destruction. Rather than clearing BAR1 page tables or recycling VA space underneath an outstanding owner, `LiveEngine::restore_dynamic_bar1` fails closed (`NV_ERR_IN_USE`), keeping the engine slot, BAR1 VA spans, and underlying VRAM extents pinned in retained recovery (blocking GPU re-activation with `-EBUSY`) until every surviving GEM/NVKMS buffer frees its cookie and the subsequent `retry_retained_recovery` pass completes hardware PTE re-sparsification and BAR1 TLB invalidation. Globally unique monotonic 32-bit allocator generations encoded in cookie bits `[63:32]` prevent stale cookies from hot-removed devices from colliding with successor activations. Derivation evidence: [`reports/gv100-dynamic-bar1-rea/`](../reports/gv100-dynamic-bar1-rea/README.md).
- **Active-fan `SCI_FAN` PWM write / rollback boundary (`src/nvidia/src/gpu/fan_cooler.rs` `write_pwm_duty_fxp16_16_checked`, PR [#1271](https://github.com/nvdriver/nvdriver/pull/1271)):**
  - In `write_pwm_duty_fxp16_16_checked`, faults are split strictly into `pre_write` vs `post_write`:
    - **`pre_write` (`hw_may_have_changed = false`):** Initial `NV_PGC6_SCI_FAN_CFG1` trigger-clear write, shadow-probe write, priv-locked untouched register readback (`readback == raw1`), and eligible `NV_PGC6_SCI_FAN_CFG0` write failures (when no trigger was cleared or `CFG1` still reads back unchanged) — runtime skips rollback for that cooler.
    - **`post_write` (`hw_may_have_changed = true`):** Faults after hardware may have changed — including the `NV_PGC6_SCI_FAN_CFG1` update write, post-write `UPDATE_TRIGGER` latch poll, or same-duty shadow-probe restore readback (`restore_rb == None`) — retain `applied_mask`, mark the cooler's hardware mode unconfirmed (`pwm1_enable` invalidated to `-ENODATA`), and fail closed into runtime recovery/teardown restoration rather than attempting speculative nested MMIO rollback on the faulting cooler.
  - Similarly, on teardown when the `NV_PGC6_SCI_FAN_CFG1` boot-duty restore write itself encounters a PRI fault or readback failure, the fan runtime slot records the failed restore and exits fail-closed without issuing unbounded retry loops against an unresponsive BAR0 target.

### Accepted Fail-Closed Boundaries (GV100 PMU VOLT & P0 Recovery)

PR [#1313](https://github.com/nvdriver/nvdriver/pull/1313) (see [reports/gv100-pmu-volt-boost-rea/README.md](../reports/gv100-pmu-volt-boost-rea/README.md)) intentionally enforces three conservative fail-closed boundaries instead of attempting speculative multi-fault recovery:

- **Shared-FBQ transport latch:** All PMU RPCs share one FBQ transport; once it latches failed during bring-up or teardown (e.g. timeout or `BIT_HALT`), no secondary recovery transport or PMU reset is attempted, and teardown leaves pending voltage recovery pinned rather than falsely claiming restoration.
- **Deferred Phase 3 bring-up / clock recovery:** If optional PERF/PMGR group upload fails after partial installation, automatic VBIOS voltage scaling is skipped rather than retrying over half-initialized PMU state; if persisted Phase 3 clock recovery (`PendingP0Phase3`) cannot verify the live rail or confirm all four NAFLLs, `p0_boost` stays conservatively disabled and recovery remains pinned until resolved or retired by a verified cold reset.
- **Unrecoverable pre-raise baseline:** Startup refuses to raise the LOGIC rail from a baseline below the board's write floor outside rollback readback tolerance unless restorable.

### Accepted Fail-Closed Boundaries (GV100 PMU Active Fan Curve)

PR [#1315](https://github.com/nvdriver/nvdriver/pull/1315) (see [reports/gv100-pmu-fan-curve-rea/README.md](../reports/gv100-pmu-fan-curve-rea/README.md)) intentionally enforces conservative fail-closed boundaries around PMU `RM_PMU_UNIT_FAN` active blower ownership:

- **Active-fan cooling safety gate on PMU-owned `SCI_FAN` boards:** On active-fan `GV100` boards that depend on Level-2 PMU-owned `SCI_FAN` closed-loop blower control (`10de:1dba` Quadro GV100, `10de:1d81` TITAN V, or any VBIOS active cooler bound to `SCI_FAN`), offline DCB GPIO, `PWR_CHANNEL` (`GROUPS[7]`, BIT `'P'` `+0x3c`), and `FAN_COOLER`/`FAN_POLICY` preflight runs before uploading PERF/PMGR groups so invalid fan-only VBIOS tables send zero PMU RPCs. If preflight rejects, VBIOS/GPIO parse fails, `PMGR_GPIO_INIT_CFG` fails, `FAN_COOLER`/`FAN_POLICY` `CMD_SET` fails, `FAN_LOAD(1)` is rejected/unacknowledged (`pmu_fan_state != Loaded`), or a prior shared-FBQ transport failure prevents fan load, GPU open remains alive on VBIOS boot blower PWM + BAR0 silicon thermal throttling, logs Stage 11 step 6 (`0x8000_005a`), and **blocks LOGIC rail voltage raises and P0 clock boosts above safe boot defaults** (`p0_fan_cooling_blocked = true`) while still permitting mandatory pending voltage/Phase 3 teardown rollback. Passive Tesla V100 (`ConfirmedPassive`) remains completely exempt.
- **PMU board-power copy-out ordering & degraded shared-FBQ telemetry:** When PMU board-power polling is required (`want_pmu_power`, i.e. no BAR0 INA3221 or `v100_pmu_power=1`), `pmu_run_power_copy_outs` runs BEFORE optional fan prereqs/`FAN_LOAD(1)` (`PmgrPostUploadOrder::PowerThenFan`) so fan rejections cannot prevent initial `status_shape` arming or power acquisition; if a subsequent fan RPC faults the shared FBQ transport, later `pmu_power_read` polls fail closed cleanly (`status_shape = None`, Stage 8 logged) without speculative PMU resets. On INA3221 boards (`!want_pmu_power`, `PmgrPostUploadOrder::FanThenVolt`), `FAN_LOAD(1)` runs BEFORE optional automatic VBIOS VOLT scaling.
- **Uncertain `FAN_LOAD` ownership & unconfirmed `FAN_LOAD(0)` teardown:** A missed `FAN_LOAD(1)` reply after doorbell publication (`Ok(TIMEOUT)` with latched transport failure) or transport `Err` transitions `PmuFanState` to `LoadUncertain`. On teardown, if the shared FBQ transport already failed or `FAN_LOAD(0)` is rejected/unacknowledged before PMU detach, `teardown_gv100_pmu_fan` logs Stage 11 step 5, records `NOTE_PMU_FAN_UNLOAD_INCOMPLETE` (`0x504d_007d`), and fails the PMU runtime hold outcome rather than treating a clean detach as confirmed fan release (without masking any prior retirement error).
- **PMU-owned cooler limit immutability (`0x2080_c531`):** Runtime does not push live `FAN_COOLER BOARDOBJGRP_SET` updates to the active PMU; `FanCoolerState::apply_cooler_control` (PR [#1271](https://github.com/nvdriver/nvdriver/pull/1271)) returns `NV_ERR_NOT_SUPPORTED` for unapplied cooler limit/gain or RPM-simulation mutations while preserving NVML read-modify-write manual duty and `bDefault=1` AUTO restore.
