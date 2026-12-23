# Rewindiam integration build — P100 / GP100 (release 2026-12-23, PR #2277)

This branch (`p100/integration-20261222`, tag `p100-integration-20261222`) is a **personal integration build** in the
`Rewindiam/nvdriver` fork. It combines open community PRs for the GP100/Tesla P100 with our
P100 work (PMU clock plan, per-card tables, P13 board power, tests) on top of the verified
`p100/master` tree. It is **not** affiliated with or endorsed by the upstream `nvdriver`
project. License and copyright notices of the original project are preserved (MIT; see
`LICENSE`, `NOTICE.txt`, `licenses/`).

## Release 2026-12-23 — PR #2277 branch

Current branch: `p100/pr2277-release-20261222` (tag `p100-release-20261223`, PR #2277 head
`p100/gles-render17-20261222` fast-forwarded to `ac74eb88`; `p100/integration-20261222`
updated to the same tip). Includes the GP100/P100 bring-up lineage, GFX render/NVML/ECC
parity work, upstream master `b2e8705d` via merge `b9a416a3`, P2P on translating IOMMU
(opt-in `p2p_iommu=1` identity BAR map / `2` `dma_map_resource` IOVA; default `0`),
`/proc/driver/nvidia/suspend{,_depth}` + entry gate + opt-in `rtd3_enable` (default `0`),
and the runtime-teardown `nvidia_rs_rm_api_lock` self-deadlock fix (`ac74eb88`).

Build/validation on 2x Tesla P100-PCIE-16GB, Ubuntu kernel 7.0.0-48-generic:

- `nvidia_rs.ko` sha256 `206d33a45a82596893863e2d0d992e96be2a19b3fa60a9e4539db584520ecfd7`
  (23,402,896 B); `modeset` `a2ad6aee…`, `drm` `769e9841…`, `peermem` `4955c1a7…`.
- Gates: `make check` rc=0; `cargo test --workspace` rc=0 (`nv-rs-core` 4182/0/174);
  `tools/test_kernel_unit.sh` 494/0; clippy `-D warnings` rc=0; `make modules` +
  `check_kernel_module.py` passed; kernel-module-gate tests OK; EDU guest module builds.
- Hardware: translated IOMMU + `p2p_iommu=1` PASS 47/0: **P2P 10.2 / 10.2 GB/s** verify
  ok=True, acceptance 22/0/0, LLM bench N=5 median 76.2 tok/s, Xid/AER 0 (no `iommu=pt`);
  `iommu=pt` + `p2p_iommu=0` PASS 45/0 (P2P 10.2/10.2 GB/s, bench 73.4);
  PM window PASS 39/0 (procfs suspend/suspend_depth, D3hot/D0, entry gate,
  `pm_test=devices` systemd order and direct dpm, clean reboot, Xid/AER 0);
  final smoke PASS 49/0 (bench 76.0, GLES ES3/ES30, Vulkan clear/compute/graphics,
  s-egl dev0/dev1, fan N/A, ECC parity); prior 12 h soak on base `12a76d52`: 9,650
  cycles, median 72.29 tok/s, errors=0, 3D 72/72.
- RTD3 runtime-suspend window (2026-12-23): PASS on headless config without `nvidia_rs_drm` —
  `rtd3_enable=1 rtd3_delay_ms=500`, both GPUs `runtime_status=suspended` + PCI D3
  (`d3cold_allowed=1`; ACPI node exposes no `power_resources_D3cold`, so D3hot is likely),
  wake by `nvidia-smi -L` rc=0 (~30 s), CUDA probe OK, faults=0, then conf/initramfs and
  full modules restored. This validates headless runtime suspend/PCI D3 only; D3cold
  itself is not established. Known limitations found: `gpu-fan-control` polling nvidia-smi
  and `nvidia_rs_drm` probe (holds runtime PM usage=1) prevent autosuspend — follow-up.
- Not validated on hardware: D3cold specifically (PCI D3 observed; D3hot is likely), real
  s2idle, `p2p_iommu=2` fallback mode, RTD3 with `nvidia_rs_drm` loaded. S3 absent / S4
  blocked by swap on the test host.

RTD3 runtime-suspend evidence (2026-12-23): runtime R3 status Enabled (fine-grained) on both GPUs;
without `nvidia_rs_drm` both suspended immediately, lspci D3/D3, wake `nvidia-smi -L`
rc=0, probe OK, faults=0; after restore health 200 and acceptance 22/0/0. With
`nvidia_rs_drm` loaded, runtime PM `runtime_usage=1` after DRM probe (diag log), so
autosuspend does not engage until DRM is unloaded or fixed.

Production options used on the test host: `uvm_sysfs_compat=1 runtime_engines=1
pci_target=0000:02:00.0,0000:03:00.0 gp100_cold_post=1 gp100_pmu_rtos=4 gp100_pmu_step=15
gp100_pmu_perf=1 gp100_pmu_hub=1 gp100_pmu_plan_top=0 p100_hbm_ndiv=62 gp100_pmu_i2c=1
gp100_pmu_ladder=0` (B state: `iommu=pt`, no `p2p_iommu`, no `rtd3_enable`).

### Master merge validation (2026-12-23, merge commit `7061a297`)

PR #2277 head `p100/gles-render17-20261222`, `p100/pr2277-release-20261222` and
`p100/integration-20261222` fast-forwarded to the latest master merge chain
`5d349eb1` (`91c71a14`) -> `a9c882a9` (`54d3806f`) -> `c9ac31d9` (`b88354a2`) ->
`7061a297` (`15854f27`). Resolution keeps our P2P/PM/RTD3/GP100 line and adopts
upstream's newer helpers/tests: GP100 generic `Records`/`GP100_OLD_PACK_LOG` with our
`Gp100Inputs.lazy_graphics` and `pmu_loader` out parameter (#2325), checked
`LiveEngine::evict_ctx_checked`/`live_stop_unconfirmed` with GP107
`mark_gp107_context_stopped` + `stop_copy_channel_checked` for copy channels, the FIFO
`deferred_nested` free queue (our list-order tests), upstream `pascal_sm_order`
(stride checks + GP102 P40 vectors), unified `FAMILY_DESCRIPTORS` extraction (keeping
our GP107 extractor changes), HMM H2 mm shutdown in `nv_rs_uvm_release` with our
`t_locked` hold timing, and the PMU fan cooler info/status path (0x2080852e/852f) with
our GP100 N/A behavior (pwm/identity/pmu_status forced to None on GP100). Stale
upstream GP100 "no CUDA" warning was not taken (GP100 CUDA works on this line);
duplicate helpers/functions were dropped or renamed (`prom_bit_token_v2`,
`is_gp100_pcie_16gb`, duplicate `pascal_global_sm_order` test).

- Final merged KO: `nvidia_rs.ko` sha256
  `394bcb333b411dee632c79e6c414903bea3115636a86bfe5dd0887145f6f219c` (21,578,448 B);
  drm `8196a8b3…` (1,603,776 B), modeset `3cbe2261…` (2,793,872 B), peermem
  `2d570113…` (372,248 B).
- Gates on final tree: `make check` rc=0; `cargo test --workspace` rc=0;
  `tools/test_kernel_unit.sh` 526/0; `make modules` + `check_kernel_module.py` rc=0;
  kernel-module-gate gate_cases 37 / archive 6 / symbol-conformance 27 OK; EDU
  `nv_rs_edu_test.ko` builds.
- Hardware revalidation on 2x Tesla P100-PCIE-16GB with the final merged KO:
  `iommu=pt` / `p2p_iommu=0` B-state PASS 45/0 (P2P 10.2/10.2 GB/s, acceptance 22/0/0)
  + final smoke PASS 49/0; translated IOMMU / `p2p_iommu=1` A-state PASS 47/0
  (acceptance 22/0/0); PM window PASS 39/0; RTD3/D3cold headless PASS (both GPUs
  `runtime_status=suspended` + PCI D3/D3; wake `nvidia-smi -L` rc=0 in ~31 s with a
  90 s timeout; CUDA probe OK; faults=0), conf/initramfs/full modules restored;
  return to B verified PASS 45/0 and final smoke PASS 49/0.
- Constraints unchanged: RTD3 not validated with `nvidia_rs_drm` loaded (DRM probe holds
  a runtime-PM usage reference); real s2idle and `p2p_iommu=2` not validated; S3 absent /
  S4 blocked by swap on the host.

### Master merges through 2bbe9e84 and PR #2277 review fixes (2026-12-23)

The branch also merges upstream master through `c4590f64`, `cffcce62` and
`2bbe9e84` (`#2388` runtime activation/deactivation node-lock serialization and
`#2163` DMA O(1) sync/single-segment path) and includes the PR #2277 review
fixes: bounded entry-gate wait and PM recovery state, declaration-probed
`iommu_map` GFP argument, P2P readiness refresh after live removal, native-root
retention for channels and pending cleanup, recorded-board fan scope, PROM
bounds, dynamic VA allocation within the target `VASPACE_SIZE` geometry, UVM
L2-eviction pin retention and semaphore rollback hold, `PFIFO_CFG0` (`0x2004`)
PBDMA count, floor-warning state, generation-checked pending events,
optimization-safe Python self-tests and offline PM test mocks.

- Final merged KO: `nvidia_rs.ko` sha256
  `349e4a24cfa71249845e59648356f2af4e4ece6006da41b8dab1859039f33106`
  (21,710,640 B); modeset `39c6d28f…` (2,794,408 B), drm `8196a8b3…` (1,603,776 B),
  peermem `2d570113…` (372,248 B).
- Gates: `make check` rc=0; `cargo test --workspace` rc=0;
  `tools/test_kernel_unit.sh` 542/0; `make modules` + `check_kernel_module.py`
  rc=0; kernel-module-gate cases 37 / archive 6 / symbol-conformance 27 OK;
  EDU guest module builds (largest conservative fixed stack 1016 B <= 1024 B).
- Hardware revalidation on 2x Tesla P100-PCIE-16GB with the final KO:
  `iommu=pt` / `p2p_iommu=0` B-state PASS 45/0 (P2P 10.2/10.2 GB/s, acceptance
  22/0/0, LLM bench N=5 median 76.9 tok/s); translated IOMMU / `p2p_iommu=1`
  A-state PASS 47/0 (P2P 10.2/10.2 GB/s, acceptance 22/0/0, bench median 76.0);
  return-B PASS 44/0 (no-bench); PM window PASS 39/0 (procfs suspend/suspend_depth,
  D3hot/D0, entry gate, `pm_test=devices` systemd order and direct dpm, Xid/AER 0);
  RTD3 headless pass (both GPUs `runtime_status=suspended`, PCI D3/D3,
  `d3cold_allowed=1`, wake `nvidia-smi -L` rc=0, CUDA probe OK, faults=0;
  D3cold specifically not established), conf/initramfs/full modules restored;
  final smoke PASS 49/0 (GLES ES3/ES30, Vulkan clear/compute/graphics,
  s-egl dev0/dev1, fan N/A, ECC parity, faults=0). Test host returned to the B
  state on this KO.
- Constraints unchanged: RTD3 with `nvidia_rs_drm` loaded (DRM probe holds a
  runtime-PM reference), real s2idle and `p2p_iommu=2` not validated; S3 absent /
  S4 blocked by swap on the test host.

### Upstream 0dbf61fa merge and full-review fixes (2026-12-23, KO `6e011aaf`)

The branch merges upstream master through `0dbf61fa` (#2395 late RC record
notification, #2099 Quadro RTX 4000 Mobile field report, #2397 GV100 PMGR
channel polling, #2396 PMU FixedSurface fan/therm slots, #2398 GV100 PMGR
type-0 TGP policies, #2399 `rmapi` live fan telemetry under a leaf spinlock)
and includes the PR #2277 full-review fixes: runtime-PM reference across the
procfs suspend classification, unmapping retained allocations under the
allocation lock, P2P readiness cleared before peer maps are removed, pending
event restore for a new activation, counting the `ActiveAcrCycle` lease in
the runtime-suspend discount, stale GP100 dump removal on failed emit, link
training settle before the legacy BIF baseline, `enable_staged` preserved on
GP107 context stop, aligned first dynamic VA candidate,
`reported_mclk_khz` for both GP100 P-state handlers, shared-root fallback on
`native_space_pdb` `Ok(None)`, expansion-ROM pointer relocation for the GP100
P-state table, `NOT_SUPPORTED` for `0xc0e1_0105` without valid ECC v4.1
data, `request_firmware_direct` for the optional GP100 image, and the
firmware pack path in this file.

- Final KO: `nvidia_rs.ko` sha256
  `6e011aaf528ccb7e886c7982d74a6c096281ce9289c142ee8c575c634d52e0a6`
  (21,762,568 B); modeset `39c6d28f…` (2,794,408 B), drm `8196a8b3…` (1,603,776 B),
  peermem `2d570113…` (372,248 B).
- Gates: `make check` rc=0; `cargo test --workspace` rc=0;
  `tools/test_kernel_unit.sh` 544/0; `make modules` + `check_kernel_module.py`
  rc=0; EDU guest build rc=0 (largest conservative fixed stack 1016 B <= 1024 B).
- Hardware revalidation on 2× Tesla P100-PCIE-16GB with the final KO:
  `iommu=pt` / `p2p_iommu=0` B-state PASS 45/0 (P2P 10.2/10.2 GB/s verify
  ok=True, acceptance 22/0/0, LLM bench N=5 median 75.3 tok/s); translated
  IOMMU A-state (`p2p_iommu=1`) PASS 47/0 (10.2/10.2, 22/0/0, bench median
  75.8); return-B PASS 44/0 (`--no-bench`); PM window PASS 39/0; headless RTD3
  pass (both GPUs `runtime_status=suspended`, PCI D3/D3, `d3cold_allowed=1`,
  wake `nvidia-smi -L` rc=0, CUDA probe OK, faults=0; D3cold specifically not
  established; conf/initramfs/full modules restored); final smoke PASS 49/0
  (GLES ES3/ES30, Vulkan clear/compute/graphics, s-egl dev0/dev1, fan N/A, ECC
  parity, faults=0). Test host left in the B state on this KO.
- Constraints unchanged: RTD3 with `nvidia_rs_drm` loaded (DRM probe holds a
  runtime-PM reference), real s2idle and `p2p_iommu=2` not validated; S3 absent /
  S4 blocked by swap on the test host.

### Upstream c3f4b92b and 61535624 merges (2026-12-23, KO `96a5e8a8`)

The branch merges upstream master through `c3f4b92b` (#2359 hwmon fan
`pwm1`/`fan1_input`, #2400 `uvm_r620` cancelled fault trace, #2401 `gsp_event`
RC_TRIGGERED Xid fields, #2402 DCB 4.x/4.1 GPIO tables, #2403/#2393
`driver_profile` review, #2404 Kepler GK10x engine table, #2386 HOST engine
event wake, #2410 refuse runtime worker start during AER recovery, #2412 BIT
directory header validation, #2413 VBIOS Fan Cooler Table extent) and then
`61535624` (#2408 clear PBDMA interrupts only on the PBDMAs the chip has).

- Conflicts resolved: `gpu_owner.c` `nv_rs_gpu_owner_runtime_start` takes the
  general `aer_recovering` refusal (`-EAGAIN`) before and under
  `runtime_lock`, keeps the GP107 reclaim and stopping/quarantine guards, and
  keeps `request_firmware_direct` for the optional GP100 image;
  `rmapi_engine.rs` `clear_pfifo_pbdma_intrs_inner` bounds the PBDMA walk by
  the chip fixed count or `NV_PFIFO_CFG0` (`0x2004`, SD-80), keeps the PFIFO
  servicing claim and PBDMA device-method servicing/GP100 note, and ends the
  walk on a PRI-fault `INTR_0` without skipping the `0x2100` acknowledgement.
- Final KO: `nvidia_rs.ko` sha256
  `96a5e8a8dc4274ec9cba7351253b57edf98041ac1d4c495da64ebce67b6130cc`
  (21,796,144 B); modeset `39c6d28f…` (2,794,408 B), drm `8196a8b3…` (1,603,776 B),
  peermem `2d570113…` (372,248 B).
- Gates: `make check` rc=0; `cargo test --workspace` rc=0;
  `tools/test_kernel_unit.sh` 555/0; `make modules` + `check_kernel_module.py`
  rc=0; EDU guest build rc=0 (largest conservative fixed stack 1016 B <= 1024 B).
- Hardware revalidation on 2× Tesla P100-PCIE-16GB with KO `96a5e8a8`:
  `iommu=pt` / `p2p_iommu=0` B-state PASS 45/0 (P2P 10.2/10.2 GB/s verify
  ok=True, acceptance 22/0/0, LLM bench N=5 median 74.7 tok/s); translated
  IOMMU A-state (`p2p_iommu=1`) PASS 47/0 (10.2/10.2, 22/0/0, bench median
  76.8); return-B PASS 44/0 (`--no-bench`); PM window PASS 39/0; headless RTD3
  pass (both GPUs `runtime_status=suspended`, PCI D3/D3, `d3cold_allowed=1`,
  wake `nvidia-smi -L` rc=0, CUDA probe OK, faults=0; D3cold specifically not
  established; conf/initramfs/full modules restored); final smoke PASS 49/0
  (LLM bench median 74.7 tok/s, GLES ES3/ES30, Vulkan clear/compute/graphics,
  s-egl dev0/dev1, fan N/A, ECC parity, faults=0). Test host left in the B
  state on this KO.
- Constraints unchanged: RTD3 with `nvidia_rs_drm` loaded (DRM probe holds a
  runtime-PM reference), real s2idle and `p2p_iommu=2` not validated; S3 absent /
  S4 blocked by swap on the test host.

### Upstream b5c281ec merge (2026-12-23, KO `1e7e36c8`)

The branch merges upstream master through `b5c281ec` (#2249 Tesla P40 clock
controls from the VBIOS tables, #2415 PROM BIT count limit, #2426 retired page 0
kept out of the video memory pool, #2424 bridge fixture single-thread, #2427
ga10x command push test, #2419 runtime worker lifecycle tests, #2423 PMU tagged
rail SET ownership, #2425 BIT token slot sizing). Conflicts resolved:
`rmapi_node.rs` keeps the P100 InfoROM scope beside the P40 Tesla clocks;
`inforom_spi.rs` takes the bounded PBL scratch and the shared `PblEntries`;
`pmu_fbq.rs` keeps `lost_reply_fails` and adds `in_poll`; `gpu.rs` keeps the
recorded-board/P40 2x-domain scope (`is_gp100_recorded_board` or
`tesla_clocks`) while preserving the GP100 vpstates plan gate and the recorded
P100 vpstates; `nvml_ctrl.rs` keeps the tuned-HBM2 MCLK rule on the upstream
`put_pstate_rows` rows. Other GP100 boards keep their previous 1x answers;
the upstream P40 scope test runs the recorded P100 with `gp100_plan` held.
- Final KO: `nvidia_rs.ko` sha256
  `1e7e36c8f22f4e0bd7b59460687d1e50dd9fe2c228db38d5d72f41c2722c09b8`
  (21,903,912 B); modeset `39c6d28f…` (2,794,408 B), drm `8196a8b3…` (1,603,776 B),
  peermem `2d570113…` (372,248 B).
- Gates: `make check` rc=0; `cargo test --workspace` rc=0;
  `tools/test_kernel_unit.sh` 556/0; `make modules` + `check_kernel_module.py`
  passed (largest stack 1016 B); EDU guest build rc=0 (maxframe 1016 B).
- Hardware revalidation on 2× Tesla P100-PCIE-16GB with KO `1e7e36c8`:
  `iommu=pt` / `p2p_iommu=0` B-state PASS 45/0 (P2P 10.2/10.2 GB/s verify
  ok=True, acceptance 22/0/0, LLM bench N=5 median 75.2 tok/s); translated
  IOMMU A-state (`p2p_iommu=1`) PASS 47/0 (10.2/10.2, 22/0/0, bench median
  76.0); return-B PASS 44/0 (`--no-bench`); PM window PASS 39/0; headless RTD3
  pass (both GPUs `runtime_status=suspended`, PCI D3/D3, `d3cold_allowed=1`,
  wake `nvidia-smi -L` rc=0, CUDA probe OK, faults=0; D3cold specifically not
  established; a first attempt right after the PM window hit `refcnt=34` on
  `rmmod nvidia_rs`, restored conf and rebooted, the retry from clean boot
  passed); conf/initramfs/full modules restored; final smoke PASS 49/0
  (LLM bench median 75.7 tok/s, GLES ES3/ES30, Vulkan clear/compute/graphics,
  s-egl dev0/dev1, fan N/A, ECC parity, faults=0). Test host left in the B
  state on this KO.

### Upstream 7d7adc15 merge (2026-12-23/24, KO `8e3bf05a`)

The branch merges upstream master through `7d7adc15` (#1932 opt-in RTD3 runtime
suspend and D3cold, #2028 UVM mmap/VMA hardening, #2432/#2435/#2440 bounded BIT
PROM slots, #2423/#2433/#2434/#2436/#2438 PMU/fbq/PERF SET, #1788 GV100 cold
devinit, #1421 modeset detach, #2092/#2411/#2437 Kepler GK10x, #1241 DRM
scanout, #2316 ga10x passthrough, #2191 GP106 MCLK tables, #2389/#2391
packaging/preflight, #2430 uvm_push).

- Conflicts resolved: gpu_owner/pci_adapter/pci_driver/dmabuf_p2p/rmapi_node/
  uvm_node adopt the upstream `rtd3_enable`, `pm_hold` and runtime-suspend
  model (hold released under the spinlock, kernel open/close take and drop the
  PCI power reference, `/proc/.../power` reports `Enabled (coarse-grained)`)
  while keeping the P100 GP107 quarantine, GP100 53s stop wait, token
  kernel-open API, P2P/IOMMU forget, EDU/platform gates and CAP_SYS_ADMIN
  checks; `pci_driver.c` `nv_rs_pm_enter_d3hot` leaves D3cold/D3hot to the PCI
  core on runtime suspend (system suspend uses D3hot); modeset takes the
  upstream failed-open publishing with the P100 epoch open; `gpu.rs` keeps the
  `ActiveAcrCycle` lease and P100 runtime refs alongside `worker_parked`;
  `nvml_ctrl.rs` keeps the tuned-HBM2 MCLK rule and P100 PROM helpers on the
  upstream BIT slot readers; `ffi.c` de-duplicates the firmware stubs; the UVM
  harness carries the P100 gate/hold stubs.
- Final KO: `nvidia_rs.ko` sha256
  `8e3bf05ac9f4c30c269d874d8f38a218142e69227d6d431a7c404a22c253793d`
  (21,995,680 B); modeset `717f565b…` (2,818,160 B), drm `07284341…`
  (1,606,080 B), peermem `3df0db28…` (372,248 B).
- Gates: `make check` rc=0; `cargo test --workspace` rc=0;
  `tools/test_kernel_unit.sh` 594/0; `make modules` + `check_kernel_module.py`
  passed (largest stack 1016 B); EDU guest build rc=0 (maxframe 1016 B).
- Hardware revalidation on 2× Tesla P100-PCIE-16GB with KO `8e3bf05a`:
  `iommu=pt` / `p2p_iommu=0` B-state PASS 45/0 (P2P 10.2/10.2 GB/s verify
  ok=True, acceptance 22/0/0, LLM bench N=5 median 74.1 tok/s); translated
  IOMMU A-state (`p2p_iommu=1`) PASS 47/0 (10.2/10.2, 22/0/0, bench median
  76.7; a first A attempt was invalidated by an external
  `systemctl restart strata-inference` during model load, retry passed);
  return-B PASS 44/0 (`--no-bench`); PM window PASS 39/0; headless RTD3 pass
  (rmmod clean on the first attempt with the upstream model; both GPUs
  `runtime_status=suspended`, PCI D3/D3, `d3cold_allowed=1`, wake
  `nvidia-smi -L` rc=0, CUDA probe OK, faults=0; D3cold specifically not
  established); conf/initramfs/full modules restored; final smoke PASS 49/0
  (LLM bench median 74.9 tok/s, GLES ES3/ES30, Vulkan clear/compute/graphics,
  s-egl dev0/dev1, fan N/A, ECC parity, faults=0). Test host left in the B
  state on this KO.
- Constraints unchanged: RTD3 with `nvidia_rs_drm` loaded (DRM probe holds a
  runtime-PM reference), real s2idle and `p2p_iommu=2` not validated; S3 absent /
  S4 blocked by swap on the test host.

## Base

- `p100/master` `43370c6b` = `origin/master` `7649b91c` merged into `p100/master`
  (includes the GP100/P100 bring-up lineage from PR #1792 / `gp100-int15`, per-card PMU tables
  from PR #4, and the PMU plan / HBM work validated on 2x Tesla P100-PCIE-16GB).

## Included in this branch

| Commit | What | Author / PR |
|---|---|---|
| `81a102b8` | `gp100_pmu_ladder` defaults to 1 (recorded per-card tables are opt-in) | Rewindiam, PR #5 |
| `92d59b5d` | Merge P13 LS PMU I2C board power: 7 commits from PR #2034 (GP104/Pascal INA3221 over LS PMU I2C RPC) + GP100 build fixes `8f0a9ec0` + GP100 port `6dc4c374`, `367c2dbe` (real PMU RTOS FBQ session, `gp100_pmu_i2c=1`) | forkymcforkface (PR #2034), Rewindiam (P13) |
| `7d635602` | Merge D2 tests: 9 tests for PMU plan replay/ladder/image parsing/defaults | Rewindiam (`4bd599b6`) |
| `145777e5` | `tools/gp100_pmu/`: capture per-card PMU data, build replay and ladder tables | Rewindiam, PR #6 (`434a55e5`) |
| `32bb0c00` | Adapt default test to `gp100_pmu_ladder=1`, apply rustfmt | Rewindiam |

## Deliberately not included

- `gp100.fw` and `gp100-replay-*.bin` (per-card replay images), VBIOS dumps and any other
  NVIDIA-derived binaries — extract/build them locally, do not redistribute.
- `gp100_pmgr` (PMGR power-monitor path): on our P100 it halts the PMU after `PMGR_LOAD`
  (latch 0x3 / phase 15) — not enabled; board power is provided by P13 (`gp100_pmu_i2c`).
- Credentials, server paths, personal logs.

## Options and defaults

- `gp100_pmu_ladder=1` (default): recorded per-card tables (ladders, built-in plan, outer
  limits) are **withheld**; set `gp100_pmu_ladder=0` to opt in on cards for which the recorded
  tables match (BDF + VBIOS).
- `gp100_pmu_i2c=0` (default): opt-in board power over LS PMU I2C RPC. Requires the card's
  built-in clock plan (`gp100_pmu_rtos=4`, Stock plan). On our P100 (VBIOS 86.00.41.00.06)
  the VBIOS layout selects port 2, INA3221 addresses 0x40/0x41, inputs 0/2, offset 400 mA.
  The poller stops itself on timeout/bus error/transport failure and after 3 NACK/bad ID.
- `p100_hbm_ndiv=0` (default = stock 715.5 MHz); `62` (837 MHz) was tested and is kept for
  the stability margin on our cards.

## Verification on 2x Tesla P100-PCIE-16GB (kernel 7.0.0-48-generic)

Build: `make modules` passed (`passed: true`, stack 1016); `cargo fmt --all -- --check` clean;
`cargo test -p nv-rs-core --lib`: **4030 passed, 0 failed, 174 ignored**.

On-silicon (KO built from P13 branch `367c2dbe`, `gp100_pmu_i2c=1`, Stock plan,
`p100_hbm_ndiv=62`):

- Board power (`nvidia-smi --query-gpu=power.draw`): idle **56.3 / 57.8 W**;
  bench load max **101.0 / 131.8 W**; 15-min soak sampler median **83.2 / 120.9 W**,
  max **118.8 / 157.5 W**; limit 250 W. `hwmon` `nvdriver` `power1_average` matches
  (e.g. 56.317 / 57.761 W idle). dmesg: “board power ... W from the LS PMU I2C RPC path”.
- Performance: bench N=3 median **76.3 tok/s** (+7.2% vs 71.2 baseline), TTFT 0.06 s.
- Stability: 7 h 40 min soak (PMU plan, ndiv=62, 6038 requests) median 72.46 tok/s, 0 errors;
  15-min P13 soak (200 requests) median 72.43 tok/s, 0 errors; Xid/AER 0.
- Acceptance: **22 PASS / 0 FAIL / 0 WARN**; `e1_cuda_probe --single`: PROBE OK (devices=2);
  SM 1328 MHz, MEM 837 MHz.

## Current integration tip (2026-12-22 13:15 UTC)

Tip `p100/integration-20261222` = `87e6934e` (+ docs commit), KO sha256 `d75668a2...` on the test
server; tagged `p100-integration-20261222-3d` (code) and `p100-integration-20261222` (docs).
`cargo fmt --all -- --check` clean;
`cargo test -p nv-rs-core --lib`: **4050 passed, 0 failed, 174 ignored**; `make modules`: `passed: true`, largest stack 1016/1024.

Added on top of the P13/P13 fixes since 2026-12-21:

| Area | Commits (short) | Result on 2x P100 |
|---|---|---|
| NVML GP100 clocks/memory/persistence | P13/H1/H2 + `persist_default_enable` | `persistence_mode=Enabled` on both after reboot; SM 1328 / MEM 837 MHz |
| EGL/GLES context (P0-1/P0-2) | `8d855ee1` | `s-egl-probe all` passed=6 (GL/default, GLES es2/es3) on both, same as stock |
| Per-space native PDB (P0-3) | `d40c2b8b` | GLES context/clear path reaches rendering; EGL tests green |
| Channel native_dirs allocator (P0-3b) | `2e19d170` | `RM_ALLOC class=0xc06f status=0x51` eliminated |
| BAR1 framebuffer maps outside USERD span (P0-3c) | `939b0101` | GLES `clear+readPixels` OK `(64,128,191,255)` for ES3 and ES3.0 on both cards |
| NVML ECC aggregate from InfoROM ECC v4.1 (0xc0e10105) | `7fe4b950`, `65d9e801` | GPU 03:00.0 Aggregate SBE 33 / DBE 102 (matches stock); GPU 02:00.0 all 0 (erased records rejected) |
| PCIe P2P via `iommu=pt` | GRUB option on server, not a commit | `CanAccessPeer/EnablePeerAccess` OK, 10.24 GB/s peer copy (stock 0.2 GB/s), D2D 322 GB/s |
| Stock comparison | 2-phase stock boot | LLM bench rs 75.1-75.5 vs stock 71.8-72.8 tok/s; soak 72.3-72.9 vs 69.4; cuFFT on par/better; OpenCL 64/64 |
| GP100 GR engine classes (P0-3d/P0-3e) | `0e9c2aab`, `38704fe8` | I2M `0xa140` and 3D `0xc097` admitted as GR classes (`RM_ALLOC 0xa140/0xc097 0x56` gone) |
| ECC Mode from InfoROM EEN parity (P0-4) | `38caed6b`, `37d1e6d9` | GPU 02:00.0 ECC Mode Disabled/Disabled + N/A counters, GPU 03:00.0 Enabled 33/102 — exact stock parity |
| FIFO17 0x801707 returns OK with zero engine maxima (P0-3f) | `f3d9a59a` | `0x801707 0x56` gone; GLES `glBufferData` path clear |
| Engine partnerlist 0x20800147 and CE caps v2 0x20802a03 (P0-3g) | `8b9138c2` | Both controls return OK on GP100; `0x906f0101 0x57` on 0x9072 objects is not a blocker |
| FIFO17 0x801707 ZCULL graphics context properties (P0-3h) | `a2aec82d` | `0x801707 0x56` gone (alignment 0x1000, size 0x4000); draw still SIGSEGV, Vulkan -3, no new RM errors (P0-3i) |
| GR_CTXSW_ZCULL_BIND 0x20801208 returns OK (P0-3i) | `324382ff` | GR init completes and GPU work is submitted; now hits Xid 31 (`warp_esr=0x100500`, `mthd=0x1b0c`), clear=0, ~22 s steps, Vulkan -4 DEVICE_LOST; clean reboot recovers (P0-3j) |
| Graphics TSG preemption + time correlation 0x20800406 (P0-3j) | `4e191b60` | `0x20801210` and `0x20800406` return OK; first GPU work still hits Xid 31 MMU fault (`warp_esr=0x110803`, ExDetail VA `0x34ef8f000`/`0x2001df000`, channel 0) then FECS watchdog (P0-3k) |
| Native PDB for global GR ctx buffers (P0-3k) | `1f73f62f` | Golden/bundle/pagepool mapped in native root; on silicon no change: PE_2 faults on phys `off@68+0x7f000` (`0x34ef8f000`/`0x2001df000`) — eglcore addresses the buffer physically (P0-3l) |
| Native GR per-TSG MAIN context mapping (P0-3l) | `eb1faaa1` | Per-group MAIN mapped at `0x7f_0000_0000+group*0x20_0000`, instance+0x210/0x214, RAMFC bit16; on silicon no change: same Xid 31 MMU fault (`ExDetail 0x34f3cf000`/`0x2001df000`, `gr_st=0`) (P0-3m) |
| BAR1 root identity-maps full VRAM, VA limit = vram_end-1 (P0-3m) | `eb128074` | **Xid 31 eliminated (0 Xid per boot)**; P2P, acceptance, ECC all good; GLES clear still zero with ~22 s steps (timeouts, no Xid) and Vulkan `vkCreateDevice` -3 — P0-3n |
| P0-3n ZCULL bind MAIN + GR alloc bracket — **REVERTED** | `790a913f` (reverted in `57d80136`) | GLES unchanged; Vulkan probe triggered Xid 31 (`warp_esr=0xc02`, VA `0x4734000`, Ch 0x10), P2P/acceptance failed → reverted; stable KO is `951f249d` (P0-3m) (P0-3o) |
| Cloned GR header second VA pair + PBDMA 4-slot device-method clear (P0-3o/P0-3p) | `28c3f336`, `24e36f74` | Xid 0 and stable; GPU still stalls on the first GPFIFO entries (PBDMA device-method slots / channel start) — GLES ~22 s steps, clear 0, Vulkan -3 (P0-3q) |
| PFIFO stall bit 8 in gp100_events (P0-3q) | `f59c9655` | Xid 0 and stable; still GLES ~22 s steps, clear 0, Vulkan -3 — PBDMA device-method IRQ/handler likely still not invoked (`arm_pgraph_irq` not bound on serve_gp107_runtime) (P0-3r) |
| Enable PFIFO/PBDMA interrupts in gp100_events (P0-3r) | `e9e5bf1e` | **GLES 3D rendering works on both P100s**: s-egl passed=6, GLES probe passed:true (ES3/ES3.0), 20.1/19.1 µs/frame (ES3) vs stock 29.9/26.7, readback 55.9-58.8 µs vs 60.9/56.3; NVRM Xid 0; P2P/ECC OK. Open: expected PBDMA SW-method traps logged as `Xid-like pbdma` (acceptance 21/1) and Vulkan `vkCreateDevice` -3 (P0-3s) |
| Quiet routine PBDMA DEVICE traps + rc PBDMA_DEVICE bits (P0-3s) | `5c0b763b` | **GLES 3D passed:true on both cards (20.6/19.9 µs ES3 vs stock 29.9/26.7), s-egl passed=6, acceptance 22/0/0, xid_aer=0, P2P/ECC OK.** Open: Vulkan `vkCreateDevice` -3 (inside Vulkan ICD; `0x90960106` ZBC 0x56, `0x20800301` 0x40 event 0x23) — P0-3t |
| EVENT_SET_NOTIFICATION 0x20800301 OK (P0-3t) | `cd0f9e0e` | **Vulkan `vkCreateDevice` rc=0; `vkQueueSubmit`/`vkWaitForFences` OK; clear+copy+readback `CLEAR_RESULT rc=0` (clear=True).** Open: `vkCreateComputePipelines`/`vkCreateGraphicsPipelines` rc=-13 (VK_ERROR_UNKNOWN) — P0-3u. GLES 3D passed:true (18.6-23.0 µs/frame), acceptance 22/0/0, xid_aer=0 |
| Vulkan pipelines verified (probe SPIR-V header fix, no driver change) | — | **Vulkan clear=True compute=True graphics=True on both P100s** (`vkCreateComputePipelines`/`vkCreateGraphicsPipelines` rc=0, compute readback mismatches=0, graphics center=(0,255,0,255) green=1); S-EGL 6, acceptance 22/0/0, xid_aer=0, P2P OK |

3D status: GLES (ES3/ES3.0 on both cards, ~18.6-23.0 µs/frame vs stock 29.9/26.7) and Vulkan
(clear+copy+readback, compute dispatch+SSBO readback, graphics draw) both work on 2x P100;
acceptance 22/0/0, xid_aer=0, ECC mode/counters match stock; P2P, CUDA/inference unaffected.
Verification on final KO `d75668a2` (S-3D-VERIFY, 2026-12-22 13:18-13:27 UTC): 180/180 3D runs
pass (30 cycles x 6 probes), GLES medians 20.15-20.75 us/frame, Vulkan clear/compute/graphics
True 30/30, Xid 0; LLM bench N=5 median 75.1 tok/s (73.0-76.9), 6-min soak errors=0 median 72.57
tok/s — parity with previous rs builds and better than stock (71.8-72.8 / 69.4).
Final 1-hour mixed soak on KO `d75668a2` (2026-12-22 13:27-14:27 UTC): LLM 809 cycles,
errors=0, median 72.48 tok/s (min 47.53, max 78.45); 3D 12/12 cycles OK (GLES 24/24 passed:true,
Vulkan 24/24 clear/compute/graphics True); Xid 0, health 200, power 57.53/62.11 W, 43/51 C.
Remaining: longer 12-24 h soak, HBM66/L2 decode timing, D3cold, fan/idle power. `gp100_pmu_ladder=0`, `p100_hbm_ndiv=62`, `gp100_pmu_i2c=1`,
`gp100_pmu_rtos=4` used on the test server.

## One-command build from this fork (verified 2026-12-22 14:41 UTC)

Prerequisites on the build host: Linux kernel headers (`/lib/modules/$(uname -r)/build`),
Rust toolchain from `rust-toolchain.toml` (1.100.0) and the NVIDIA userspace libraries
(`libcuda.so`, `nvidia-smi`). GP100 firmware (`gp100.fw`) is not redistributed: it must be
installed as `/lib/firmware/nvidia-rs/580.178.04/gp100.fw` on the target machine (the loader
requests `nvidia-rs/580.178.04/gp100.fw`; see the extraction instructions in `docs/INSTALL.md`).

```sh
git clone --depth 1 --branch p100/integration-20261222 https://github.com/Rewindiam/nvdriver.git && cd nvdriver && make modules
```

Verified on the test server (x86_64, kernel 7.0.0-48-generic, fresh shallow clone, default
non-login PATH, no extra options): `rc=0`, 2 min 53 s, `tools/check_kernel_module.py`
`{"passed": true, ...}`, artifact `kernel-open/nvidia_rs.ko` 22,589,896 bytes,
sha256 `171b476de5fcd1a68c00d103...`. Code sections of this fresh-clone KO are identical to
the installed one (`d75668a2...`): `.text` sha256 `a3cf2927172dbb649c3aa7b9...` and `.rodata`
sha256 `b57fd5872375c7de892cf37c...` match, symbol count 21,551/21,551; only the size differs
(22,589,896 vs 22,591,240 bytes, debug/path metadata).

Companion bridges (optional for the base module; built the same way as upstream):

```sh
make uvm-bridge modeset-bridge
```

The conformance step compares exported symbols with the installed stock 580.x modules
(`modinfo -n nvidia-uvm` etc.). If the stock modules are disabled on the host (as on the test
server, `*.ko.zst.disabled-*`), point the check at decompressed 580.196.07 modules:
`NV_RS_STOCK_UVM_KO`, `NV_RS_STOCK_MODESET_KO`, `NV_RS_STOCK_DRM_KO`,
`NV_RS_STOCK_NVIDIA_KO`. Verified: both bridges build and conformance passes
(`passed: true`, reference 580.178.04 vs stock 580.196.07). No driver install or reboot is
performed by the build; the installed production KO on the test server remains the verified
`d75668a2...`.

## Build / install / rollback

```
make modules && make uvm-bridge && make modeset-bridge
# options: ... gp100_pmu_rtos=4 gp100_pmu_step=15 gp100_pmu_perf=1 gp100_pmu_hub=1 gp100_pmu_plan_top=0
#          p100_hbm_ndiv=62 gp100_pmu_i2c=1 gp100_pmu_ladder=0
```

Rollback: restore the previous `nvidia_rs.ko` and `/etc/modprobe.d/nvdriver.conf` from a
backup and reload (or reboot). For `gp100_pmu_i2c`, clearing the option returns to the
previous behaviour (power telemetry N/A).

## Attribution

Thank you to the authors of the included open PRs: **blackttc55** (gp100-int15 / PR #1792
lineage), **4claps** (per-card PMU tables / PR #4), **forkymcforkface** (PR #2034,
Pascal INA3221 over LS PMU I2C). Original project: `nvdriver/nvdriver` (MIT, QuixiAI /
Eric Hartford). This fork build is maintained by Rewindiam.
