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
- **Live PMU V/F, Power-Cap & P8 Idle (`v100_pmu_power=1` / default-on in PR [#1216](https://github.com/nvdriver/nvdriver/pull/1216)):** Automatic VBIOS-driven V/F scaling, 5 Hz power-cap governor, `nvidia-smi -pl` runtime power-limit control, and P8 `300 MHz / 650 mV` idle downclocking.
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
  - Full **Vulkan / OpenGL 3D** and **desktop Wayland/KMS display scanout** on display-equipped `GV100` cards (Quadro GV100 / TITAN V, [#994](https://github.com/nvdriver/nvdriver/issues/994)) remain pending physical silicon validation; headless compute, CUDA, NVLink, and NVENC/NVDEC are unaffected.
  - **Pre-GSP display RM fail-closed boundary (`display_fuse`):** Admitting Volta display RM objects (`0x0073`, `0xc370`, `0xc371`, `0xc372`, `0xc373`, and NvDisplay channels) requires a confirmed non-fused `NV_FUSE_STATUS_OPT_DISPLAY` snapshot (`display_fuse == Some(fuse)` with `fuse.display_present()`). When no attach snapshot has completed yet (`None`) or a PRI-fault word was read, RM admission fails closed with `NV_ERR_NOT_SUPPORTED` so headless Tesla V100 never admits display objects.
  - **TITAN V (`10de:1d81`)** physical silicon validation remains pending.

---

## Accepted Fail-Closed Boundaries

- **Dynamic BAR1 NVKMS/GEM lease retention across runtime teardown (PR [#1272](https://github.com/nvdriver/nvdriver/pull/1272)):** On 256 MiB BAR1 `GV100` SKUs (`10de:1dba` Quadro GV100, `10de:1d81` TITAN V), GPU-wide dynamic BAR1 revocation during runtime park/teardown (`kms_revoke_dyn_bar1` / `deactivate_runtime`) immediately disables CPU PTE faults and zaps all userspace VMAs and PRIME fence mappings, while any still-referenced GEM/NVKMS buffer retains its `bar1_cookie` lease until final buffer destruction. Rather than clearing BAR1 page tables or recycling VA space underneath an outstanding owner, `LiveEngine::restore_dynamic_bar1` fails closed (`NV_ERR_IN_USE`), keeping the engine slot, BAR1 VA spans, and underlying VRAM extents pinned in retained recovery (blocking GPU re-activation with `-EBUSY`) until every surviving GEM/NVKMS buffer frees its cookie and the subsequent `retry_retained_recovery` pass completes hardware PTE re-sparsification and BAR1 TLB invalidation. Globally unique monotonic 32-bit allocator generations encoded in cookie bits `[63:32]` prevent stale cookies from hot-removed devices from colliding with successor activations. Derivation evidence: [`reports/gv100-dynamic-bar1-rea/`](../reports/gv100-dynamic-bar1-rea/README.md).

### Volta `GV100` Display Kernel Runtime — Accepted Fail-Closed Boundaries

The pre-GSP Volta `v03_00` display kernel runtime (`gv100_display.rs`, `ga10x_events.rs`, `modeset_ffi.rs`, and `nvidia_rs_modeset.c`; static REA evidence in [reports/gv100-nvdisplay-runtime-rea/README.md](../reports/gv100-nvdisplay-runtime-rea/README.md)) enforces the following intentional fail-closed boundaries (offline-verified; live Quadro GV100 / TITAN V scanout testing pending):

- **Pending-dealloc channels & retained coherent DMA ownership (`0x63` `NV_ERR_STATE_IN_USE`):** When hardware channel `DEALLOC` or PRAMIN ContextDMA hash-entry invalidation cannot be confirmed during teardown, `nvidia_rs_modeset.c` transfers skipped `core_pb`, `win_pb[i]`, and `crc_notifier_buf` buffers to the module-level `nv_rs_retained_pbs` reaper (`kms_reap_retained_pbs`) rather than freeing live DMA backing. Retained entries are freed once Volta FE `CHNSTATUS == DEALLOC` (plus `FE_INST_MEM0.VALID == 0` when a hash entry remained busy) or PCI device removal/disable confirms DMA quiescence; if a module unload occurs while live display hardware still holds an unretired buffer, the buffer stays pinned with a warning rather than risking DMA-to-freed-RAM. Token-backed VRAM allocations transfer into Rust's per-extent display-orphan table and are reclaimed once overlapping channel/bind references clear.
- **Engine-wide non-Core-before-Core teardown order:** Every channel free and memory-reference retry pass retries all engine-wide `pending_dealloc` non-Core channels across all clients first, and enters Core (`0xC37D`) deallocation only when zero active or pending non-Core channels remain tracked anywhere on the GPU.
- **Independent PDISP / PMGR IRQ fault budgets:** Top-half servicing tracks separate consecutive-fault counters for `NV_PMC_INTR(0)` bit 26 (`PDISP`) and bit 21 (`PMGR`). Acknowledged `PDISP` leaves (including `head_errors`) reset only `unhandled_disp` when `partial_error` is `None`; `PMGR` AUX acks reset only `unhandled_pmgr`. Eight consecutive faults on either source mask off that PMC source (and clear `disp_armed` for `PDISP`, causing new vblank/hotplug listener registrations to fail closed).
- **Bounded channel-exception restart retries (`0..=80`):** When `clear_channel_exception` already W1C-cleared `EVT_STAT` and `EXCEPT_RESTART_SKIP_TRIGGER` fails with a non-`GPU_IS_LOST`, non-`TIMEOUT` error on any channel `0..=80` (including CursorImm `73..76`), the deferred worker schedules up to `MAX_SV_RETRIES` restart-only retries without clearing `EVT_STAT` again; `TIMEOUT` stays marked submitted-but-unconfirmed without re-issuing the trigger.
- **Late PMC display-arming failure & listener admission:** If the GV100 IRQ owner is already active when display initialization runs and `NV_PMC_INTR_EN_SET_0` display arming fails, `gv100_display::init_on_engine` rolls back and marks display initialization failed (`display_runtime_ready` fails closed, blocking `0xC37D` BAR0 window exposure and modeset stub fallback). Headless GPUs and deferred arming while the IRQ owner is off remain unchanged.
- **Post-unlock AWAKEN callback cancellation synchronization:** In-flight GV100 `0x78`/`0x7e` AWAKEN kernel callbacks are tracked under `kcb_lock` before advancing `kcb_head`; cancellation records a sequence wait under `nv_rs_rmapi_lock` and synchronizes strictly outside both `nv_rs_rmapi_lock` and `nv_rs_rm_api_lock` (with thread-ID reentrancy protection).
- **Single-stream DP 1.4 SST only:** `NV0073_CTRL_CMD_DP_SINGLE_HEAD_MULTI_STREAM_MODE` (`0x0073_136c`) returns `NV_ERR_NOT_SUPPORTED`; DP MST is out of scope for this runtime layer.

### Volta `GV100` Modeset / DRM Scanout — Accepted Fail-Closed Boundaries (PR [#1331](https://github.com/nvdriver/nvdriver/pull/1331))

The Volta `v03_00` modeset/DRM scanout layer (`nvidia_rs_modeset.c`; static `[D]` REA evidence in [reports/gv100-modeset-drm-rea/README.md](../reports/gv100-modeset-drm-rea/README.md)) adds the following intentional fail-closed boundaries on top of the kernel display runtime (offline-verified; live Quadro GV100 / TITAN V monitor scanout testing pending):

- **Primary-layer-only DMA `WindowImm` (`0xC37B`) submission (`SET_LAYER_POSITION`):** Only primary layer `0` per head allocates a DMA `WindowImm` channel (`NV_UDISP_WIN_IMM_OFFSET` = `0x6B0000 + w*0x1000`); overlay layer masks (`lmask & ~1u != 0`) fail closed with `-EINVAL`, callers without display-control/flipping permission fail closed with `-EPERM` under the canonical lock hierarchy (`nv_rs_modeset_owner_lock -> f->lock -> nv_rs_kms_lock`), and heads lacking a ready `win_imm_pb[h]` or ring space fail closed with `-ENODEV` / `-EBUSY` before any hardware write.
- **`CursorImm` (`0xC37A`) PIO capacity & bus-loss guard:** `nvdisp_cursor_pio_has_room()` requires `free_raw != 0xffffffff` and `(free_raw & 0x3f) >= 2`; pre-submit starvation fails closed with `-EBUSY`, while post-submit cursor poll timeouts after Core/Window kickoff return `-ETIMEDOUT` (never `-EBUSY`) so DRM atomic retry cannot duplicate an already-submitted flip.
- **Combined RM + FE `CHNSTATUS` retirement for `WindowImm` and failed-alloc pushbuffers:** `kms_alloc_disp_dma_channel()` transfers unconfirmed failed-alloc rings (`0x63` `NV_ERR_STATE_IN_USE` / `0x0f` `NV_ERR_GPU_IS_LOST`) directly to `nv_rs_retained_pbs`, and `kms_close_device()` requires both RM handle retirement (Window, WindowImm, Core, and CRC ContextDMA/mem handles) and Volta FE `CHNSTATUS == DEALLOC` (plus `FE_INST_MEM0.VALID == 0` when `crc_busy[i]` is set) before freeing coherent DMA backing.
