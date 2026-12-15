# NVIDIA P102-100 (`10de:1b07`) — Agentic Engineering README

> **Audience:** Autonomous coding agents, subagents, and kernel engineers modifying, testing, or rebasing NVIDIA P102-100 (`GP102`, `10de:1b07`) support in `nvdriver`.
> **Rule:** Read this document alongside root `AGENTS.md` and `CONTRIBUTING.md` before editing any GP102 clock, PMU, MCLK, DevInit, UVM, or packaging code.

---

## 1. Hardware Invariants (Do Not Violate)

These facts are verified on physical `10de:1b07` silicon (ZOTAC `19da:3474`, VBIOS `86.02.46.00.0A`, GP102 A1, `sm_61`):

| Property | Verified Value | Agent Constraint |
|---|---|---|
| PCI ID / Architecture | `10de:1b07` / GP102 A1 (`sm_61`) | Same GP102 die family as GTX 1080 Ti (`10de:1b06`), with hardware fuses below. |
| Compute / Memory | 25 SMs (3200 CUDA cores), 10 GiB (`10240 MiB`) GDDR5X, 320-bit bus | 5 active FBPs out of 6 (`fbp_count=6`, 10 active subpartitions, `0x12006c=0x0a` LTCs). Different boards fuse off different single FBPs (e.g. FBP5 fused: `0x21d38=0x20`, `0x21c00=0x20`, `active_fbp_mask=0x1f`; FBP0 fused: `0x21d38=0x01`, `0x21c00=0x01`, `active_fbp_mask=0x3e`). Always iterate by active FBP bitmask from `0x21d38`/`0x21c00`. |
| Display Engine (PDISP) | **Physically fused off** (`0x21c04 = 1`) | No PDISP vblank preamble in MCLK SEQ scripts; DPU HWCFG reads as fused off in `prepare_runtime_clock`. Never require PDISP readiness on `10de:1b07`. |
| Video Engines (NVENC / NVDEC) | **Physically fused off** (`0x084108`, `0x1c8108`, `0x1cc108` = `0xbadf1301`) | `NV_PTOP_DEVICE_INFO` exposes only `GR0`, `SEC2`, `CE0..CE3`. Do not enable NVENC/NVDEC engines or NVDEC scrubber paths on `10de:1b07`. |
| PCIe Link | **Silicon-fused Gen1 `2.5 GT/s x4`** (`~0.81–0.85 GB/s` H2D/D2H) | `force_pcie_gen` cannot override this fuse. Do not treat `0.81 GB/s` H2D/D2H as a driver regression. |
| MCLK Transitions | Direct `P8 (405 MHz) <-> P0 (5508 MHz)` | Headless SEQ1/SEQ2/SEQ3 scripts; no intermediate P5 (`810 MHz`) step on P0→P8. |
| Power / Thermal Limits | `250 W` default cap, `300 W` VBIOS max (INA3221 via PMGR) | Live die temperature via Pascal TSENSE (`0x20460`) and PMU fan curve (`gp10x_fan_pmu=1`). |

---

## 2. Codebase Map for P102-100

Use this map to locate the exact owner module before grepping or editing:

- **Board & telemetry predicates:** `src/nvidia/src/gpu/chip_arch.rs` (`is_gp102_runtime_board`, `is_gp102_legacy_telemetry`), `src/nvidia/kernel/rmapi_node.rs`
- **Firmware & headless clock bring-up:** `src/nvidia/kernel/gp107_firmware.rs` (display-fused-off DPU HWCFG, GRFIFO unstall after FECS intr), `src/nvidia/src/gpu/gp107_clock_control.rs` (FCT `0xff` sentinel handling)
- **5-FBP GDDR5X 5508 MHz MCLK P0:** `src/nvidia/src/gpu/gp10x_mclk_p0.rs`, `src/nvidia/kernel/gp107_pmu.rs`, evidence in `reports/original-mmiotrace-p102-mclk-p0-summary.json`
- **Boost 3.0 & PMU fan safety:** `src/nvidia/src/gpu/gp10x_boost3.rs`, `src/nvidia/src/gpu/gp10x_fan.rs`, `src/nvidia/src/rmapi/nvml_ctrl.rs`
- **Static Peak VF boost (`1873 MHz`, active when `gp10x_boost3=0`, optional `gp10x_boost_max_mhz` cap) + 1 Hz TSENSE guard:** `src/nvidia/src/gpu/gp107_boost.rs`, `src/nvidia/src/gpu/gp107_clock_transition.rs`, `src/nvidia/src/gpu/gp107_voltage.rs`, `kernel-open/nvidia/gpu_owner.c`
- **Cold-boot Pascal DevInit-on-PMU POST:** `src/nvidia/src/gpu/legacy_hal.rs` (`takes_pascal_devinit_cold_post`)
- **Cold-DevInit FLL teardown parity:** `src/nvidia/src/gpu/gp107_clock_fll.rs` (`clock_snapshot_word_matches`), `src/nvidia/kernel/gp107_pmu.rs`
- **Real VRAM sizing & UVM huge-page subtable reclaim:** `src/nvidia/src/mmu/vram.rs`, `src/nvidia/kernel/uvm_node.rs`, `src/nvidia/src/uvm/pde0_split.rs`
- **Ubuntu DKMS & prebuilt `.deb` packaging:** `packaging/ubuntu/` (`build-debs.sh`, `dkms-build.sh`, `scripts/nvdriver-p102-ctl`, `README.md`)

---

## 3. Known Failure Traps (Mandatory Reading)

1. **Cold-Boot First-Open Clock Gate (`0x4c47_01f6` in `src/nvidia/kernel/adapter_start.rs:2849`):**
   - On the first open after a cold BIOS POST (when `nvidia_rs` runs DevInit-on-PMU itself), `adapter_start.rs` keeps the `cold_posted` safety gate (`0x4c47_01f6`) and stays at boot clocks for that runtime worker.
   - To enter `try_gp107_runtime_clock` (Boost 3.0, 5508 MHz MCLK, PMU fan control) on the now-POSTed board, retire that worker first via `prepare_remove` → PCI unbind/rebind (or `rmmod` + `insmod nvidia_rs`), then open the device again.
2. **Cold-DevInit FLL FFR→VR Teardown Failure (`4c4701b7 = 0x40`):**
   - After cold DevInit-on-PMU POST, GPCPLL starts in FFR regime (`0x3020_030c`, `ndiv=48`).
   - PMU runtime clock control switches the FLL to VR regime (`0x1020_0305`).
   - During teardown, restoring `ndiv=48` can read back the VR word instead of the pre-runtime FFR word.
   - `clock_snapshot_word_matches` in `src/nvidia/src/gpu/gp107_clock_fll.rs` must accept this FFR→VR regime transition at identical `ndiv`; rejecting it causes `4c4701b7 = 0x40`, retains DMA backing, and blocks clean `rmmod`.
3. **Live Pad-Cal Register Drift (`0x9a0b04`, `0x9a0b08`, `0x9a0b14`, `0x9a0b18`):**
   - All four pad-calibration registers exhibit live lower-16-bit drift across MCLK cycles and temperature.
   - Always apply `pad_cal_rmw()` to all four registers; never hardcode full 32-bit constants.
4. **5-FBP vs 6-FBP Scope Guard (`0x21c14` + `0x21d38` + `0x21c00`):**
   - GTX 1080 Ti (`10de:1b06`) has all 6 FBPs/FBPAs active (`0x21c14 = 0`, `0x21d38 = 0`, `active_fbp_mask = 0x3f`) with FBP0 subp0 fused (`active_subp0 = 0x3e`, 11 GiB).
   - P102-100 (`10de:1b07`) has 5 active full FBPs (`0x21c14 == 0x21d38`, `active_fbp_mask.count_ones() == 5`, `active_subp0 == active_fbp_mask`, 10 GiB), e.g. `0x1f` (FBP5 fused) or `0x3e` (FBP0 fused).
   - Keep SEQ subp writes, training status polls, and `0x900050`/`0x900974` loops keyed strictly by `active_fbp_mask` and `active_subp0` — never assume `0..5`.
5. **Upstream PR Stack Dependencies:**
   - This branch builds on upstream open PRs `#476` (GP102 MCLK), `#483` (GP102 PMU fan), `#530` (GP102 Boost 3.0), `#568` (UVM `GPU_CACHEABLE` L2 eviction), selected commits from `#1496` (real VRAM, idle P8, power hold avg, job idle, bugfixes), and `#1554`/`#1555`/`#1559` (sysmem/IRQ/UVM perf).
   - When rebasing after any of those PRs merge to `master`, drop the superseded commits and re-run the full validation gate below.
6. **PyTorch / CUDA Testing on `sm_61`:**
   - Newer PyTorch wheels dropped Pascal (`sm_61`) kernels. Use `torch 2.5.1+cu124` (or another `sm_61`-enabled build) when running PyTorch/YOLOv5 verification.
   - Pascal lacks Tensor Cores: pure GPU compute is faster in FP32 than FP16. For host-fed vision pipelines over PCIe Gen1 x4, upload `uint8` frames and cast to FP32 on the GPU.
7. **Hardware Safety:**
   - Never run sysfs PCI `reset` on a GPU bound to stock `nvidia.ko`.
   - Never run `mmiotrace` on stock `nvidia.ko` without explicit owner approval.
   - Never issue `reboot` or `poweroff` autonomously; report the state and ask the operator.

---

## 4. Module Parameters & Operating Modes

Pre-GSP firmware must be present under `/lib/firmware/nvidia-rs/580.178.04/`.

### Recommended Daily Profile (Boost 3.0, `250 W` Default / `300 W` Max)

```text
compat_chardev_major=1 uvm_sysfs_compat=1 gp107_pmu_runtime_clock_control=1 \
gp10x_mclk_p0=3 gp10x_boost3=1 gp10x_fan_pmu=1 gp10x_idle_p8=1 gp10x_power_hold_avg=1
```

Raise the power cap to `300 W` at runtime (requires root): `sudo nvidia-smi -pl 300`.

### Peak Compute Profile (Static Peak VF `1873 MHz` + 1 Hz TSENSE Thermal Guard)

```text
compat_chardev_major=1 uvm_sysfs_compat=1 gp107_pmu_runtime_clock_control=1 \
gp10x_mclk_p0=3 gp10x_boost3=0 gp10x_fan_pmu=1 gp10x_idle_p8=1
```

Optional clock cap: `gp10x_boost_max_mhz=<MHz>`. On Ubuntu systems using the `.deb` package in `packaging/ubuntu/`, toggle modes with:
`sudo nvdriver-p102-ctl mode boost3` or `sudo nvdriver-p102-ctl mode peak`.

---

## 5. Mandatory Verification Gates

### A. Offline Gate (Must Pass Before Every Push or Hardware Load)

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
make modules
make -C src/nvidia audit-codegen
python3 tools/check_native_codegen.py
NV_RS_KERNEL_IBT=1 python3 -m unittest tests/kernel-module-gate/test_gate_cases.py
python3 tests/kernel-module-gate/test_kernel_archive.py
python3 -m unittest discover -s tests/offline -v
```

### B. Physical Silicon Acceptance Gate (`10de:1b07`)

1. **Cold boot POST:** Load `nvidia_rs.ko` on an un-posted cold-booted P102-100; confirm DevInit-on-PMU succeeds (`44490001 -> 44490004`, `10240 MiB` VRAM). Note that the first runtime worker running cold POST stays at boot clocks under the `cold_posted` safety gate (`0x4c47_01f6`); retire that worker (`prepare_remove` → PCI unbind/rebind or reload `nvidia_rs`) and confirm the next runtime open exposes Boost 3.0 / Peak VF clocks, `5508 MHz` MCLK, live temp, fan, and power in `nvidia-smi`.
2. **Clean P102-100 teardown (`prepare_remove` required):** Before unbinding `nvidia_rs.ko`, close all GPU clients and write `1` to `/sys/bus/pci/devices/<bdf>/prepare_remove` (must return success; do not unbind if `prepare_remove` refuses). Then unbind and `rmmod nvidia_rs`, and verify `dmesg` shows `4c4701b7 = 0` (no retained DMA) and clean rebind to stock `nvidia.ko` without rebooting.
3. **Correctness & performance parity:** Compare deterministic CUDA / PyTorch output checksums against stock `580.196.07`.

---

## 6. Reference Baselines (Physical Silicon `10de:1b07`, Kernel `7.0.0-44-generic`)

Evidence category: Physical silicon (`10de:1b07`, Ubuntu 24.04.5 LTS, stock userspace `580.196.07`, PyTorch `2.5.1+cu124`).

| Workload | Stock `580.196.07` (`250 W`) | `nvdriver` Boost 3.0 (`250 W` / `300 W`) | `nvdriver` Peak VF (`1873 MHz`) | Parity |
|---|---:|---:|---:|---|
| D2D Bandwidth (`512 MiB`) | `389.92 GB/s` | `389.90` / `389.95 GB/s` (cold: `389.83`) | `387.47 GB/s` | Parity (`99.4%–100.0%`) |
| STREAM Triad | `388.98 GB/s` | `389.93` / **`390.89 GB/s`** (cold: `389.94`) | `389.94 GB/s` | `+0.2%–+0.5%` |
| FP16 GEMM (`8192³`) | `9.17 TFLOPS` | `9.01` / **`9.49 TFLOPS`** | **`10.45 TFLOPS`** | `+3.5%` (`300 W`) / `+14.0%` (Peak) |
| FP32 GEMM (`8192³`) | `8.50 TFLOPS` | `8.05` / `8.49 TFLOPS` | **`9.25 TFLOPS`** | `99.9%` (`300 W`) / `+8.8%` (Peak) |
| Eager Launch (`2000 ops`) | `7.81 µs` | `7.86` / **`7.79 µs`** | `8.19 µs` | Parity |
| CUDA Graph `50-op` | `46.76 µs` | `51.25` / `49.28 µs` | **`45.61 µs`** | `-2.5%` (Peak) |
| Transformer `fwd+bwd` | `357.22 ms` | `409.21` / `388.04 ms` | **`356.17 ms`** | `-0.3%` (Peak) |
| `yolov5su` FP32 `B=1` GPU (E2E) | `78.2 FPS` (`77.8`) | `96.2 FPS` (`84.1`) at `250 W` | **`96.2 FPS`** (`84.6`) | Checksum `9.534069` exact |
| `yolov5su` FP32 `B=16` GPU (E2E) | `256.7 FPS` (`101.1`) | `240.1 FPS` (`97.6`) at `250 W` | **`262.0 FPS`** (`101.2`) | Checksum `9.547975` exact |
| `yolov5su` FP16 `B=1` GPU (E2E) | `69.1 FPS` (`68.9`) | **`87.8 FPS`** (`85.3`) at `250 W` | `86.9 FPS` (`86.7`) | Checksum `9.5473` match |
| `yolov5mu` FP32 `B=16` GPU (E2E) | `119.9 FPS` (`70.0`) | `112.9 FPS` (`67.3`) at `250 W` | **`123.4 FPS`** (`70.6`) | Checksum `9.507871` exact |
| `yolov5mu` FP16 `B=16` GPU (E2E) | `107.6 FPS` (`81.6`) | `99.9 FPS` (`77.0`) at `250 W` | **`109.5 FPS`** (`82.1`) | Checksum `9.513532` exact |
