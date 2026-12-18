# Quadro GV100 32GB (`10de:1dba`) Silicon Parity & Before/After Benchmark Report

This report documents bare-metal physical-silicon bring-up, parity testing, and out-of-the-box before/after performance measurements across **6× Quadro GV100 32GB** (`10de:1dba`) operating alongside **2× Tesla V100-PCIE-16GB** (`10de:1db4`) on the same 8-GPU host (`gpumax`).

All evidence categories are kept strictly separate per [AGENTS.md](../AGENTS.md) §1:
- **`[A]` Static REA:** disassembly / binary analysis of stock `580.178.04` `nv-kernel.o_binary` and `gv100.fw` (Rec `[66]`), plus captured Quadro GV100 VBIOS PROM (`BIT 'P'` / `BIT 'C'` / `DCB 4.1`).
- **Replacement-Hardware Execution:** live bare-metal runs of `nvidia_rs.ko` on physical Quadro GV100 32GB and Tesla V100-PCIE-16GB GPUs (kept strictly distinct from `[O]`/`[T]` stock observations, as no stock proprietary rebind runs were performed).
- **Offline / Guest Validation:** unit tests, kernel module ABI/IBT gate, and QEMU EDU non-IOMMU + IOMMU guest suites.

> **Honest Scope Notes:**
> - **TITAN V (`10de:1d81`):** shares the exact Volta `GV100` active-fan, 256 MiB BAR1, VBIOS PMU `VOLT`/`FAN`, and workstation `CLK_PROG 1.0` code paths and offline unit tests, but **physical TITAN V silicon testing remains pending**.
> - **Display (`NvDisplay v03_00` DP/HDMI scanout):** remains at `25%` offline scaffolding and is tracked in follow-up display PRs.
> - **Graphics (Vulkan / OpenGL 3D):** remains at `25%` offline parity with Tesla V100.
> - **NVDEC / NVENC bitstream codecs:** host `gpumax` does not have `libnvcuvid.so` or `libnvidia-encode.so` installed, so only the `nvlink` and `bus` sections of `cuda-nvdec-nvenc-nvlink-parity` executed on this machine (both `rc=0`).
> - **No stock proprietary head-to-head rebind:** per `AGENTS.md` §1.7, GPUs were never rebound back to stock `nvidia.ko` after `nvidia_rs.ko` touched them; all performance deltas below compare **`nvidia_rs.ko` before (`master` baseline)** vs **`nvidia_rs.ko` after (PRs 1–7 integrated)** on the exact same physical GPUs.

---

## 1. Test Hardware & Topology (`gpumax`)

- **Host:** Supermicro `X10DRG-O+-CPU`, dual Broadcom PEX9797 PCIe switches, Linux `7.0.0-48-generic`, CUDA 13.0 runtime (`libcuda.so` 580.196.07 userspace), PyTorch (`2.10.0+cu128` for `before` baseline runs; `2.11.0+cu126` with cuDNN 9.10.2 & NCCL 2.28.9 for `after` runs), `llama.cpp` (`sm_70` CUDA).
- **Module Load Parameters (Out-of-the-Box Default, Zero Tuning Flags):**
  ```sh
  insmod kernel-open/nvidia_rs.ko 'pci_target=*' runtime_engines=1
  ```
- **8-GPU Mixed Volta Population:**
  - **6× Quadro GV100 32GB** (`10de:1dba`, 256 MiB BAR1, active blower `SCI_FAN`, ECC enabled by default, 250 W TGP cap, VBIOS `VOLT_RAIL v1.0 es=13`, boot rails `0x3b..0x3f = 668.75..693.75 mV`):
    - GPU 0 (`0000:04:00.0`, boot `681.25 mV`) `<->` GPU 1 (`0000:06:00.0`, boot `693.75 mV`): **NV4** (4 active NVLink 2.0 links across dual bridges)
    - GPU 2 (`0000:07:00.0`, boot `668.75 mV`, lowest-voltage bin) `<->` GPU 3 (`0000:08:00.0`, boot `687.50 mV`): **NV3** (3 active NVLink 2.0 links)
    - GPU 5 (`0000:0d:00.0`, boot `687.50 mV`) & GPU 7 (`0000:0f:00.0`, boot `681.25 mV`): standalone (0 NVLinks)
  - **2× Tesla V100-PCIE-16GB** (`10de:1db4`, passive cooling `FanCoolerTablePtr == 0`, 250 W TGP cap, VBIOS `VOLT_RAIL v1.0 es=12`, boot rail `0x43 = 718.75 mV`):
    - GPU 4 (`0000:0c:00.0`) & GPU 6 (`0000:0e:00.0`)

---

## 2. Key Architectural Root Causes Resolved (`[A]` Static REA + Replacement-Hardware Execution)

1. **Workstation SKU Facts, ECC & Power Fallback (PR 1):** Workstation power cap (`250 W`) fallback, VBIOS `BIT 'P'` ECC/clock/InfoROM plumbing, UVM `LiveUvmGpuRegistration` (`pci_subsystem_id`, `effective_ecc_enabled`, `gr_fs`), and HBM2 backoff hardening.
2. **Per-Link NVLink Discovery & `PCE2LCE` Bonding (PR 2):** R580 PTOP/IOCTRL fused link discovery (`gv100_discovered_nvlink_mask`) and exact `NV2`/`NV3`/`NV4` CE-to-PCE bonding tables (`Table[6]` for 1–2 links, `Table[4]` for 3–6 links), unlocking `+63.0%` NV4 unidirectional P2P throughput (`56.23 -> 91.64 GB/s`) and full PCIe Gen3 x16 host DMA (`3.21/3.35 -> 12.13/13.19 GB/s`).
3. **Active Fan Telemetry, `SCI_FAN`, RM Controls & `hwmon` (PR 3):** VBIOS Fan Cooler `1.0` (`BIT 'P' +0x58`, `_nv013029rm`) and Fan Policy `1.0` (`+0x5c`, `_nv013030rm`) parsers, `SCI_FAN` PWM/tach telemetry, RM fan controls (`0x2080_c520..0x2080_c534`), and `/sys/class/hwmon` fan exposure (while leaving passive Tesla V100 untouched as `[N/A]`).
4. **Dynamic BAR1 Windowing & VMA Revocation (PR 4):** Dynamic BAR1 virtual-address allocator and live VMA revocation (`unmap_mapping_range`) for 256 MiB BAR1 SKUs, verified live with 16 MiB mapped above the 256 MiB boundary (`0` mismatches, `Used: 16 -> 0 MiB` on revocation).
5. **VBIOS-Driven `RM_PMU_UNIT_VOLT` + `VOLT_RAIL v1.x es >= 7` Fix (PR 5):** Exact R580 `PWR_POLICY v3x`, `VOLT_DEVICE_PWM`, `VOLT_RAIL_3X` (`_nv000915rm` progressive field ladder `es >= 7`, covering both Tesla V100-PCIE `es=12` and Quadro GV100 `es=13`), `VOLT_POLICY`, and `THERM_DEVICE[0]`/`THERM_CHANNEL[0]` upload before `VOLT_LOAD`, plus live `VOLT_RAIL GET_STATUS` `voltMaxLimituV` gating and clean boot-voltage rollback on unload.
6. **PMU `RM_PMU_UNIT_FAN` (`0x12`) Closed-Loop Active Blower Curve (PR 6):** Exact `gv100.fw` Rec `[66]` / `_nv027073rm` `FAN_COOLER` (`0x16` @ SS `0x010650`), `FAN_POLICY` (`0x17` @ SS `0x011060`, including `_nv013030rm` -> `_nv027098rm` `4.0 °C` heat-up / `16.0 °C` cool-down IIR hysteresis), and `FAN_LOAD(1/0)` lifecycle after `PMGR`/`GPIO`/`THERM` prerequisites. Eliminated the `28%` stuck-fan thermal climb (`85 °C` throttling -> `58–68 °C` active `38–56%` blower curve across all 6 cards).
7. **VBIOS `CLK_PROG 1.0` Slave Fabric Ratios & Static-NAFLL Droop Guardband (PR 7):** Decoded Quadro GV100 VBIOS `BIT 'C' +0x0c` (`CLK_PROG 1.0 prog[4]`): `XBAR = 95%`, `NVD = 90%`, `SYS = 93%` of master `GPC`. Scaling `[XBAR, NVD, SYS]` proportionally with `GPC` (including during thermal step-down/recovery) eliminated the `+155 MHz` `SYSCLK` overclock that caused PCIe `CmpltTO` under peak `di/dt` droop on worst-bin `07:00.0` (`0x3b`), while adding `+115 mV` static-NAFLL guardband and sustained `1350 MHz @ 1000 mV` (`XBAR 1282.5 / NVD 1215.0 / SYS 1252.5 MHz`) default with zero Tesla V100 behavioral change.

---

## 3. Before vs. After Performance Benchmarks (Replacement-Hardware Execution)

Measured using [tools/perf_bench.py](../tools/perf_bench.py) (`--queued-transfers`; `before` baseline captured on PyTorch `2.10.0+cu128`, `after` captured on PyTorch `2.11.0+cu126`) and `llama-bench` (`Qwen3-0.6B-Q8_0.gguf` for single-GPU; `Qwen4-35B-A3B-UD-Q8_K_XL.gguf`, `58.00 GiB` / `62.3 GB` decimal, 56.4B params for multi-GPU).

### 3.1 Quadro GV100 32GB Single-GPU (`04:00.0` Before vs. After, plus 6-Card Spread)

*(Quadro GV100 runs with ECC enabled and stock `850.5 MHz` HBM2 by default, explaining its `~615 GB/s` STREAM Triad vs. ECC-off `877.5 MHz` Tesla V100-PCIE `~846 GB/s`.)*

| Metric | Before (`master`, GPU 0 `04:00.0`) | After (PR 1–7, GPU 0 `04:00.0`) | After Range (All 6× Quadro GV100) | Delta (GPU 0 Before → After) |
|---|---:|---:|---:|---:|
| **PCIe Pinned H2D** (256 MiB) | `3.21 GB/s` | **`12.13 GB/s`** | `11.77–12.13 GB/s` | **+277.9% (3.78×)** |
| **PCIe Pinned D2H** (256 MiB) | `3.35 GB/s` | **`13.19 GB/s`** | `13.17–13.19 GB/s` | **+293.7% (3.94×)** |
| **FP16 Tensor Core GEMM** (`8192³`) | `76.57 TFLOPS` | **`100.73 TFLOPS`** | `100.73–100.88 TFLOPS` | **+31.6%** |
| **FP32 GEMM** (`8192³`) | `10.27 TFLOPS` | **`13.58 TFLOPS`** | `13.58–13.59 TFLOPS` | **+32.2%** |
| **CUDA Graph 50-op Replay** | `107.22 µs` | **`83.24 µs`** | `82.26–84.36 µs` | **-22.4% latency** |
| **Transformer Layer Fwd + Bwd** | `18.499 ms` | **`15.419 ms`** | `15.419–15.440 ms` | **-16.6% time** |
| **Memory-Bound LayerNorm + GELU** | `3.491 ms` | **`3.418 ms`** | `3.416–3.422 ms` | **-2.1% time** |
| **`llama.cpp` Prompt Eval (`pp512`, `Qwen3-0.6B`)** | `2,442.95 tok/s` | **`2,765.03 tok/s`** | `2,765.03–2,814.90 tok/s` | **+13.2%** *(up to +15.2%)* |
| **`llama.cpp` Token Gen (`tg128`, `Qwen3-0.6B`)** | `56.50 tok/s` | **`60.69 tok/s`** | `60.69–60.78 tok/s` | **+7.4%** *(up to +7.6%)* |
| **HBM2 STREAM Triad** (ECC on, `850.5 MHz`) | `614.73 GB/s` | **`614.81 GB/s`** | `614.66–614.84 GB/s` | Parity |
| **Peak Load Temp / Active Blower** | `85 °C` *(stuck 28%)* | **`61 °C`** *(48% active)* | `58–68 °C` *(38–56%)* | **-17 to -27 °C** |

### 3.2 NVLink 2.0 Direct P2P (`NV4` & `NV3`)

| Link Topology | Before (`master`) | After (PR 1–7) | Delta |
|---|---:|---:|---:|
| **NV4 (`GPU 0 <-> GPU 1`, 4 links)** Unidirectional | `56.23 GB/s` | **`91.64 GB/s`** | **+63.0%** |
| **NV4 (`GPU 0 <-> GPU 1`, 4 links)** Bidirectional | `112.58 GB/s` | **`126.41 GB/s`** | **+12.3%** |
| **NV3 (`GPU 2 <-> GPU 3`, 3 links)** Unidirectional / Bidirectional | — | **`68.90 / 98.38 GB/s`** | Active (`peer: true`) |

### 3.3 Multi-GPU Large-Model LLM Inference (`Qwen4-35B-A3B-UD-Q8_K_XL`, 58.00 GiB / 62.3 GB, 56.4B params)

*(Usable ECC-on VRAM is `31.5 GiB` (`32,256 MiB`) per Quadro GV100 out of `32.0 GiB` nominal HBM2.)*

| Configuration | Aggregate Usable ECC VRAM | `pp512` (tok/s) | `tg128` (tok/s) | Notes |
|---|---:|---:|---:|---|
| **2× Quadro GV100 (`GPU 0,1`, NV4)** | `63.0 GiB` *(64 GiB nominal)* | **`853.49 ± 19.95`** | **`55.54 ± 0.06`** | Fits 58.00 GiB model over NV4 bridge |
| **4× Quadro GV100 (`GPU 0,1,2,3`, NV4 + NV3)** | `126.0 GiB` *(128 GiB nominal)* | **`1,426.73 ± 12.51`** | **`57.22 ± 0.09`** | `+67.2%` prefill scaling |
| **6× Quadro GV100 (`GPU 0,1,2,3,5,7`)** | `189.0 GiB` *(192 GiB nominal)* | **`1,403.54 ± 11.71`** | **`57.24 ± 0.09`** | All 6 Quadro GV100s simultaneous, 0 faults |

### 3.4 Collateral Uplift on Tesla V100-PCIE-16GB (`0c:00.0` / `0e:00.0`, PR 5 `VOLT_RAIL v1.0 es=12` Fix)

Previously, `VOLT_RAIL v1.0 es=12` on Tesla V100-PCIE-16GB was rejected by an overly strict `es >= 13` check, holding the card at boot rail `718.75 mV` (`1290 MHz`). Accepting `_nv000915rm`'s `es >= 7` progressive field ladder unlocks live `718.75 -> 950 mV` (`1425 MHz` GPC / `1380 MHz` XBAR) out of the box:

| Metric | Before (`master`, GPU 4 `0c:00.0`) | After (PR 1–7, GPU 4 `0c:00.0`) | After (GPU 6 `0e:00.0`) | Delta (GPU 4) |
|---|---:|---:|---:|---:|
| **FP16 Tensor Core GEMM** (`8192³`) | `96.76 TFLOPS` | **`106.81 TFLOPS`** | `106.83 TFLOPS` | **+10.4%** |
| **FP32 GEMM** (`8192³`) | `12.96 TFLOPS` | **`14.37 TFLOPS`** | `14.35 TFLOPS` | **+10.9%** |
| **HBM2 D2D Copy** (`512 MiB`) | `714.74 GB/s` | **`820.40 GB/s`** | `820.09 GB/s` | **+14.8%** |
| **Transformer Layer Fwd + Bwd** | `14.270 ms` | **`13.457 ms`** | `13.474 ms` | **-5.7% time** |
| **CUDA Graph 50-op Replay** | `79.69 µs` | **`75.05 µs`** | `78.22 µs` | **-5.8% latency** |
| **`llama.cpp` `pp512` / `tg128`** (`Qwen3-0.6B`) | `3,217.82 / 77.48 tok/s` | **`3,409.90 / 78.52 tok/s`** | `3,407.52 / 78.46 tok/s` | **+6.0% / +1.3%** |

---

## 4. Hardware Parity Suite Verification (Replacement-Hardware Execution)

All tests below ran on the integrated PR 1–7 build across the physical 6× Quadro GV100 + 2× Tesla V100-PCIE host with zero Xid/ECC/AER errors outside intentional fault-injection tests:

| Suite / Test | Scope | Result |
|---|---|---|
| **8-GPU Out-of-the-Box Boot & `nvidia-smi`** | All 6× Quadro GV100 (`1350 MHz @ 1000 mV`, active fan `38–56%`, 250 W cap, ECC On) + 2× Tesla V100-PCIE (`1425 MHz @ 950 mV`, passive `[N/A]`) | **PASS** (0 false boot-voltage warnings, 0 PMU halts) |
| **`cuda-parity-suite`** | Full cuBLAS, cuBLASLt, cuFFT, cuRAND, cuSPARSE, cuSOLVER, NVRTC, VMM, Graphs, Streams, Events, IPC, Managed Memory on Quadro GV100 | **PASS** (`passed: true`) |
| **`cuda-large-vram-parity`** | `4.5 GiB` (`>4 GiB` `3×1.5 GiB`) multi-buffer VRAM + 512 MiB D2D + `2048³` FP16 GEMM + `64³` 3D cuFFT + 512-node Graph on `31.5 GiB` usable ECC VRAM | **PASS** (`passed: true`) |
| **`cuda-multigpu-parity`** | Multi-GPU NV4 direct P2P allreduce / store across `GPU 0 <-> GPU 1` | **PASS** (`passed: true`, 0 mismatches) |
| **`cuda-vmm-p2p-parity`** | VMM P2P + POSIX FD IPC + stream-ordered pool P2P | **PASS** (`passed: true`) |
| **`bar1-dyn-live-test`** | 16 MiB CPU-mapped BAR1 allocation above 256 MiB physical window + live VMA revocation | **PASS** (`RC=0`, 0 mismatches, `Used: 16 -> 0 MiB`) |
| **`cuda-rc-recovery-parity`** | Deliberate MMU page fault (`FaultVA 0xdeadbe0000`, Xid 31 -> `cudaErrorIllegalAddress = 700`), GR reset, post-fault recovery | **PASS** (`passed: true`, `fault_sync_rc=700`, `fresh_proc_ok=true`, `phase3_ok=true`) |
| **`pytorch_nccl_cudnn_parity.py`** | PyTorch `2.11.0+cu126` + cuDNN 9.10.2 + NCCL 2.28.9 DDP on NV4 Quadro GV100 pair | **PASS** (`passed: true`) |
| **`cuda-nvdec-nvenc-nvlink-parity`** | NVLink caps/status & bus checks (`libnvcuvid`/`libnvidia-encode` absent on host) | **PASS** (`caps_rc=0`, `status_rc=0`, `bus rc=0`) |
| **Worst-Bin `07:00.0` (`0x3b`) Heat-Soak & Final Review Build** | 4/4 back-to-back heat-soaked sweeps + post-review re-verification (`4.0 °C` IIR hysteresis, GPUs 2, 0, 4) | **PASS** (0 faults, 0 AER, `61–65 °C`, `48–52%` fan) |
| **Clean 8-GPU Unbind & `rmmod`** | Unbind all 8 PCI devices + `rmmod nvidia_rs` | **PASS** (`6/6 FAN_LOAD(0)` status `0`, 0 incomplete restores, `tainted=12800`) |
