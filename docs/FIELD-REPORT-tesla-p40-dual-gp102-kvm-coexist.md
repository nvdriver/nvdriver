# Field report: two Tesla P40 (GP102) in a KVM guest, coexistence mode, master + #545

Status: **`master` loads but cannot run CUDA on GP102 (FECS/ACR gap, self-diagnosed); #545 runs the full CUDA checklist clean. The card never leaves P8 under any load tested, including 99 % SM compute.** Written 2027-01-01 against `master` `3f19491c137b2bbf32e6da94cc3ec6cacc6b01ae` and #545 head `7b1470fa`. This complements the bare-metal dual-P40 report (`FIELD-REPORT-tesla-p40-dual-gp102.md`): this box is a VM without IOMMU, running the stock driver on the second card for the coexistence runs, on a second VBIOS revision (`86.02.23.00.00` vs `86.02.23.00.01`).

All results are live-silicon runs on the machine described, except the offline gate. Corrections are welcome.

## Environment

- **GPUs:** 2× Tesla P40 (`10de:1b38`, VBIOS `86.02.23.00.00`), ECC Disabled, passive cooling.
  - `0000:04:00.0`: production card, on stock `nvidia.ko` 580.196.11 for the coexistence runs. It was off stock only during the full-takeover window needed for the `driver_bench` B capture (see that section), when stock `nvidia.ko` was unloaded so the two drivers were not loaded together; it went back to stock afterwards (see Rollback).
  - `0000:05:00.0`: test card, handed to `nvidia_rs` for the window.
- **Host:** KVM guest on Unraid 7.4.1; **no IOMMU groups exposed to the guest**, so no VFIO guest
and no nested passthrough. Coexistence mode per the #2127 checklist note.
- **OS:** Ubuntu 26.04 (forky/sid), kernel `7.0.0-56-generic`, Secure Boot off.
- **Toolchain:** rust `1.100.0` (repo-pinned), gcc 15.2, `make modules` clean.
- **Userspace:** stock 580.196.11 for the production card; `nvidia_rs` runs used
`tools/rmapi_namespace_launcher.py` with 580.178.04-matching userspace.
- **Stock baseline [O]:** GPU0 P0 1417 MHz SM / 3615 MHz mem, 89 °C, 158.8 W (inference load);
GPU1 P0 1303 MHz / 3615 MHz, 55 °C, 51.4 W idle-ish. Both cards healthy.

## Offline gate

The following named offline checks PASS on both commits, numbered so nothing can miscount (`make modules` and its verification are one item): (1) `make modules` + `tools/check_kernel_module.py` (`passed: true`, `largest_stack` 1016), (2) `fmt`, (3) `clippy`, (4) `cargo test --workspace`, (5) `audit-codegen`, (6) `check_native_codegen.py`, (7) `test_gate_cases.py`, (8) `test_kernel_archive.py`. These named checks are what we ran; they are not the repo's full offline gate. `tools/validate_all.sh --offline` was attempted and timed out at 590 s with pre-existing `test_driver_bench` failures (7 failures + 7 errors, reproduced on clean master), so it is reported as attempted-not-passed rather than counted.

## Load (both branches)

`pci_target` only selects a probe candidate; it does not take a device away from stock NVIDIA. So the idle test card (`0000:05:00.0`) must be released from stock first. Do this only when nothing uses it; unbinding does not wait for clients. Leave `0000:04:00.0` bound to stock.

Preflight, before unbinding anything: stop every client of the test card first (we stopped
the five GPU1 inference containers; unbind does not wait for open fds), confirm the driver
symlink reads `nvidia`, and record a dmesg baseline plus the card's `lspci -vv` `LnkSta:`
line. Read `LnkSta:` on the KVM host using the card's host PCI address — every link-state
figure in this report is a host-side read — and take it both before unbind and after rebind.

```sh
echo 0000:05:00.0 | sudo tee /sys/bus/pci/drivers/nvidia/unbind
```

```sh
sudo insmod kernel-open/nvidia_rs_dma_retention.ko   # REQUIRED first on master
sudo insmod kernel-open/nvidia_rs.ko pci_target=0000:05:00.0 runtime_engines=1 \
     driver_version=580.178.04
```

Check that the test card is now owned by `nvidia_rs`, before any userspace command:

```sh
basename "$(readlink /sys/bus/pci/devices/0000:05:00.0/driver)"   # must print nvidia_rs
```

If it prints anything else, or nothing, stop and do not open `/dev/nvidia*`.

Stop conditions: if the driver link survives the unbind, or `rmmod nvidia_rs` reports
"Module is in use" after a successful unbind, stop — do not retry in a loop and do not
force it with PCI `remove`/`rescan`; on GP102 that refusal was seen (twice, refcount 2)
to persist through both after an MMU-fault wedge (#1754), and only a reboot released the
module. Rebinding to stock additionally requires post-rebind verification — `nvidia-smi`
lists the card, `LnkSta:` matches the preflight baseline (ours returned from Gen1 x4 to
the stock 8GT/s x4 without a reboot), and no new NVRM/Xid lines appear in dmesg; `rmmod`
success alone is not proof.

On a revision that declares `gp107_pmu_runtime_clock_control`, pass it as a separate variant, not in the shared command above, for example `... driver_version=580.178.04 gp107_pmu_runtime_clock_control=0`. The parameter is not declared under `kernel-open/` at master `3f19491c`; it is declared on #545 `7b1470fa`, where both clock-control variants were run (see the P8 section for the exact load commands).

dmesg: `Rust PCI/DMA preparation complete; runtime engines armed for first open`. `tools/bind_dev_nodes.sh` was skipped (stock driver owns `/dev/nvidia*`); every userspace command was wrapped in the launcher.

## master `3f19491c`

- `tools/run_hardware_first_open.py` PASS on this commit — Level-1 result of our #1616 validation
report (https://github.com/nvdriver/nvdriver/issues/1616#issuecomment-8288051454): `passed: true`,
`first_open: ENOTSUP` (read-only register inventory), `inventory_words: 107`,
`static_mismatches: 0`, label `p40-1b38-master`.
- Loads clean; nodes `/dev/nvidia-rs-0000:05:00.0`, `-rmapi-ctl`, `-uvm`, `/dev/nvidia-rsctl`.
- `nvidia-smi` via launcher: `No devices were found` — NVML enumerates via
`/proc/driver/nvidia/gpus`, which `nvidia_rs` skips while stock owns the procfs tree (dmesg: `/proc/driver/nvidia already exists; skipping procfs tree`).
- `cuInit` → `rc=100`. Driver's own dmesg verdict:
`CUDA does not run on this GPU yet: ... the graphics controller FECS is not running and this driver does not start it (FECS CPUCTL 0x00000010, ACR did not run)`.
- Also logged: `Direct firmware load for nvidia-rs/580.178.04/gp10x.fw failed with error -2`
(hint names `tools/extract_gv100_firmware.py --family gp10x`), `x86 PAT WC unsupported or disabled`, and `rt RM_CONTROL cmd=0x205/0x216 status=0x1f`.

## #545 `7b1470fa`

- Adds `/dev/nvidia-rs-rmapi-gpu0`; **`--gpu-node 0=/dev/nvidia-rs-rmapi-gpu0` is required** —
with the default node `cuInit` returns rc=100 silently.
- `nvidia-smi` works through the launcher: `Tesla P40 ... 24576 MiB, P8, 544/405 MHz`.
- CUDA checklist, 3 fresh runs (live silicon): `device_count=1`, vram 24064 MiB (nvidia-smi
reports 24576), `ctx_create` 0.051/0.063/0.069 s, 64 MiB fill+verify `mismatches=0` every run.
- D2D 64 MiB × 50: **13.3 GB/s payload** (26.6 GB/s r+w), identical in all runs; sustained
2000 × 64 MiB in 10.1 s = 13.3 GB/s.

## The P8 pinning (the interesting part)

Under **every** load tested the card stayed `P8, 544 MHz SM / 405 MHz mem`:

1. Copy-engine D2D (10 s sustained): P8 throughout, 39 °C.
2. Genuine compute — sm_60 FMA-burn cubin (the raw PTX source text passed to `cuModuleLoadData` returned
rc=218, `CUDA_ERROR_INVALID_IMAGE`; the `ptxas`-produced sm_60 cubin from that same PTX loaded and ran — whether JIT is
unsupported or the PTX path fails for another reason is not established here), 256 blocks × 1024
threads, 280 launches / 15 s, `nvidia-smi` showing 99 % SM util: P8 throughout, 48→49 °C.
3. With `gp107_pmu_runtime_clock_control=1` on #545 `7b1470fa` (`sudo insmod kernel-open/nvidia_rs.ko pci_target=0000:05:00.0 runtime_engines=1 driver_version=580.178.04 gp107_pmu_runtime_clock_control=1`): the card *opens* at P0 (1480/1251 MHz) but drops to
P8/405 the moment sustained compute starts and stays there; launch count identical to the `=0` run (279 vs 280, same command with `=0`).

So this is not "DMA not counted as load" — compute does not boost either, under either parameter value. Expected P0 mem is 3615 MHz; the 405 MHz memory floor may be at most a partial cause of the D2D rate, and does not by itself account for the gap to the bench figures (see the benchmark section). The two P40 runs on #2127 at the same P8/405 MHz state report 13.3 GB/s payload / 26.6 GB/s r+w (Va55 — identical to this card) and 11.4 / 22.7 GB/s (greg-a-atkinson), and the checklist quotes 22–27 GB/s r+w at P8. Our checklist figure is consistent with those once the payload/r+w convention is matched; that comparison does not cover the bench figures; the new data point here is that the card *holds* P8/405 MHz during sustained SM compute, which those runs did not observe (clocks during the copy loop were not sampled).

## PCIe link state under `nvidia_rs` (host-side observation)

Host-side `lspci` on the physical link (the guest view is virtualized): stock holds the card at `8GT/s x4 (downgraded)`; while `nvidia_rs` #545 holds it (loaded, idle, no open fds) the speed drops to `2.5GT/s (Gen1, downgraded)` at x4; after unbind → `rmmod` → rebind to stock it recovers to `8GT/s x4` without reboot. Consistent with idle-park behavior; no persisting stuck-at-Gen1 after unload in this single cycle. Full three-state capture in the [PR #3320 thread](https://github.com/nvdriver/nvdriver/pull/3320#issuecomment-8289179296).

## Benchmark (same GPU, same kernel, `--quick`, GPU idle)

Captured with `tools/driver_bench.py` per [docs/DRIVER_BENCHMARK.md](DRIVER_BENCHMARK.md); scrubbed bundle at [benchmarks/results/pascal/tesla-p40-20270101-addf4f74.json](../benchmarks/results/pascal/tesla-p40-20270101-addf4f74.json). A = stock 580.196.11 [O], B = #545 `7b1470fa` (live silicon). Userspace note for self-containment: arm A ran on stock userspace `580.196.11`; arm B ran through `tools/rmapi_namespace_launcher.py` with `580.178.04`-matching userspace against the `580.178.04`-declared `nvidia_rs`, so the arms differ in userspace version as well as driver. Note: `driver_bench.py` refuses to run in coexistence mode — `loaded_module()` requires exactly one of {`nvidia`, `nvidia_rs`} in `/proc/modules` — so the B capture needed a full-takeover window. The first-touch/VRAM-touch regressions may be partly explained by the P8/405 MHz floor above; that is a possible partial cause only. The rest of the slowdown, including the transfer-rate and D2D regressions, is unexplained. Two flags for maintainers: (1) the bench's `d2d_gbps` (32 MiB `cuMemcpyDtoD_v2`, 93.5 → 0.334 GB/s) is a different measurement shape from the checklist's 64 MiB × 50 D2D (13.3 GB/s payload on the same #545 build) — 40× slower than the checklist figure on the same driver, unexplained, possibly bench-path-specific; (2) the host-side physical link measured `2.5GT/s x4 (downgraded)` while `nvidia_rs` held the card versus `8GT/s x4` under stock (see the [PR #3320 comment](https://github.com/nvdriver/nvdriver/pull/3320#issuecomment-8288066184) thread), so the PCIe-transfer metrics (`pageable/pinned h2d/d2h`) carry up to ~4× link-state confound; the link state was not controlled for the on-device metrics (D2D, VRAM alloc/touch) either, so they are not shown to be unaffected by it.

**A** · nvidia 580.196.11 Tesla P40 (pascal, compute 6.1, 24400 MiB, 10de:1b38)  
Benchmark tool 3 · git `3f19491c137b2bbf32e6da94cc3ec6cacc6b01ae`  
Module version 580.196.11 · Ubuntu 26.04 · kernel 7.0.0-56-generic · CUDA driver API 13000  
persistence disabled, nvidia-persistenced running, initial GPU state unknown  
Run settings · `python3 tools/driver_bench.py run --quick --reps 3 --llm-backend cuda` · timeouts 20 s per test, 3600 s per LLM backend.

**B** · nvidia_rs Tesla P40 (pascal, compute 6.1, 24100 MiB, 10de:1b38)  
Benchmark tool 3 · git `3f19491c137b2bbf32e6da94cc3ec6cacc6b01ae`  
Module version 0.4.0 · Ubuntu 26.04 · kernel 7.0.0-56-generic · CUDA driver API 13000  
persistence disabled, nvidia-persistenced not running, initial GPU state unknown  
Run settings · `python3 tools/driver_bench.py run --quick --reps 3 --timeout 60 --llm-backend cuda` · timeouts 60 s per test, 60.0 s per LLM backend.

A = nvidia 580.196.11 Tesla P40  
B = nvidia_rs Tesla P40

**Verdicts** · 14 better / 22 worse / 3 within noise / 5 unavailable

**Largest regressions** · managed_untouched_alloc_us (1.93e+03×), managed_untouched_free_us (803.547×), vram_64_mib_first_touch_us (282.818×), d2d_gbps (0.004×), pageable_h2d_gbps (0.007×)  
**Largest improvements** · small_alloc_contended_us (0.012×), vram_3072_mib_alloc_us (0.016×), vram_1024_mib_alloc_us (0.018×), init_us [1] (0.019×), vram_64_mib_alloc_us (0.022×)

Values are median (p95). Ratio is B/A. Minimum effect is 5%.

Bracketed numbers point to notes below the tables.

Unavailable includes missing, skipped, partial and non-comparable metrics.

### Startup

| Metric | A | B | Ratio | Verdict |
| --- | ---: | ---: | ---: | --- |
| init_us [1] | 174 ms (p95 192 ms) | 3.32 ms (p95 3.36 ms) | 0.019× | better |
| init_first_context_us [1] | 232 ms (p95 245 ms) | 75.5 ms (p95 79.9 ms) | 0.325× | better |
| module_unload_us | skipped (probe user_skipped) | skipped (probe user_skipped) | — | unavailable |
| module_load_us | skipped (probe user_skipped) | skipped (probe user_skipped) | — | unavailable |

### Contexts

| Metric | A | B | Ratio | Verdict |
| --- | ---: | ---: | ---: | --- |
| warm_context_create_us | 48.4 ms (p95 50.8 ms) | 66.9 ms (p95 70.3 ms) | 1.382× | worse |
| warm_context_destroy_us | 24.4 ms (p95 25.2 ms) | 8.11 ms (p95 8.16 ms) | 0.333× | better |
| warm_context_cycle_us | 72.8 ms (p95 76 ms) | 75 ms (p95 78.4 ms) | 1.029× | within noise |
| context_2_create_us | 45.7 ms (p95 48.9 ms) | 69.6 ms (p95 72.8 ms) | 1.525× | worse |
| context_3_create_us | 47.1 ms (p95 59.4 ms) | 91.7 ms (p95 98.3 ms) | 1.947× | worse |
| context_after_free_us | 64.9 ms (p95 65.1 ms) | 58.8 ms (p95 61 ms) | 0.907× | better |

### VRAM alloc

| Metric | A | B | Ratio | Verdict |
| --- | ---: | ---: | ---: | --- |
| vram_64_mib_alloc_us | 3.14 ms (p95 3.16 ms) | 67.8 us (p95 88.9 us) | 0.022× | better |
| vram_64_mib_first_touch_us | 355 us (p95 356 us) | 100 ms (p95 100 ms) | 282.818× | worse |
| vram_64_mib_alloc_and_touch_us | 3.49 ms (p95 3.52 ms) | 100 ms (p95 101 ms) | 28.770× | worse |
| vram_64_mib_free_us | 524 us (p95 529 us) | 128 us (p95 168 us) | 0.244× | better |
| vram_1024_mib_alloc_us | 6.15 ms (p95 6.31 ms) | 113 us (p95 127 us) | 0.018× | better |
| vram_1024_mib_first_touch_us | 5.05 ms (p95 5.1 ms) | 101 ms (p95 127 ms) | 19.912× | worse |
| vram_1024_mib_alloc_and_touch_us | 11.2 ms (p95 11.4 ms) | 101 ms (p95 127 ms) | 8.989× | worse |
| vram_1024_mib_free_us | 5.61 ms (p95 5.66 ms) | 177 us (p95 188 us) | 0.032× | better |
| vram_3072_mib_alloc_us | 6.16 ms (p95 6.34 ms) | 99.3 us (p95 131 us) | 0.016× | better |
| vram_3072_mib_first_touch_us | 14.5 ms (p95 14.5 ms) | 201 ms (p95 229 ms) | 13.852× | worse |
| vram_3072_mib_alloc_and_touch_us | 20.7 ms (p95 20.9 ms) | 201 ms (p95 229 ms) | 9.724× | worse |
| vram_3072_mib_free_us | 6.7 ms (p95 6.74 ms) | 150 us (p95 179 us) | 0.022× | better |

### Contention

| Metric | A | B | Ratio | Verdict |
| --- | ---: | ---: | ---: | --- |
| small_alloc_idle_us | 106 us (p95 120 us) | 27.1 us (p95 28.6 us) | 0.255× | better |
| small_alloc_contended_us | 1.99 ms (p95 2.04 ms) | 24.8 us (p95 128 us) | 0.012× | better |

### Transfers

| Metric | A | B | Ratio | Verdict |
| --- | ---: | ---: | ---: | --- |
| pinned_h2d_gbps | 3.24 GB/s (p95 3.3 GB/s) | 0.337 GB/s (p95 0.337 GB/s) | 0.104× | worse |
| pinned_d2h_gbps | 3.24 GB/s (p95 3.25 GB/s) | 0.34 GB/s (p95 0.341 GB/s) | 0.105× | worse |
| pageable_h2d_gbps | 2.8 GB/s (p95 2.82 GB/s) | 0.0208 GB/s (p95 0.0209 GB/s) | 0.007× | worse |
| pageable_d2h_gbps | 2.75 GB/s (p95 2.77 GB/s) | 0.0209 GB/s (p95 0.0209 GB/s) | 0.008× | worse |
| d2d_gbps | 93.5 GB/s (p95 93.9 GB/s) | 0.334 GB/s (p95 0.334 GB/s) | 0.004× | worse |
| host_register_us | 828 us (p95 1.27 ms) | 841 us (p95 1.64 ms) | 1.015× | within noise |

### Mapped/BAR1

| Metric | A | B | Ratio | Verdict |
| --- | ---: | ---: | ---: | --- |
| mapped_host_get_pointer_us | 6.64 us (p95 7.07 us) | 14.6 us (p95 19.5 us) | 2.205× | worse |
| mapped_host_gpu_read_gbps | 3.18 GB/s (p95 3.23 GB/s) | 0.169 GB/s (p95 0.169 GB/s) | 0.053× | worse |
| mapped_host_gpu_write_gbps | 3.15 GB/s (p95 3.16 GB/s) | 0.168 GB/s (p95 0.169 GB/s) | 0.053× | worse |
| bar1_cpu_read_gbps | skipped (BAR1 DMA-BUF mmap not supported by this CUDA/driver) | skipped (BAR1 DMA-BUF mmap not supported by this CUDA/driver) | — | unavailable |
| bar1_cpu_write_gbps | skipped (BAR1 DMA-BUF mmap not supported by this CUDA/driver) | skipped (BAR1 DMA-BUF mmap not supported by this CUDA/driver) | — | unavailable |

### Managed memory

| Metric | A | B | Ratio | Verdict |
| --- | ---: | ---: | ---: | --- |
| managed_gpu_first_touch_pages_per_s | 696 k pages/s (p95 698 k pages/s) | 154 k pages/s (p95 156 k pages/s) | 0.221× | worse |
| managed_cpu_readback_us | 15 ms (p95 15.2 ms) | 4.21 ms (p95 4.32 ms) | 0.281× | better |
| managed_untouched_alloc_us | 8.59 us (p95 11.5 us) | 16.6 ms (p95 17.1 ms) | 1.93e+03× | worse |
| managed_untouched_free_us | 6.6 us (p95 7.18 us) | 5.3 ms (p95 5.48 ms) | 803.547× | worse |

### Sync/launch

| Metric | A | B | Ratio | Verdict |
| --- | ---: | ---: | ---: | --- |
| empty_stream_event_sync_us | 3.23 us (p95 3.5 us) | 8.68 us (p95 13.1 us) | 2.683× | worse |
| empty_kernel_submit_us | 6.74 us (p95 9.73 us) | 14.1 us (p95 20.8 us) | 2.092× | worse |
| empty_kernel_launch_and_sync_us | 33.4 us (p95 105 us) | 53.1 us (p95 62.4 us) | 1.588× | within noise |

### Tools

| Metric | A | B | Ratio | Verdict |
| --- | ---: | ---: | ---: | --- |
| smi_wall_us [1] | 465 ms (p95 465 ms) | 114 ms (p95 114 ms) | 0.245× | better |
| vulkan_wall_us [1] | skipped (probe tool_missing) | skipped (probe tool_missing) | — | unavailable |

[1] Persistence or initialization may differ (A: persistence disabled, nvidia-persistenced running, initial GPU state unknown. B: persistence disabled, nvidia-persistenced not running, initial GPU state unknown). These timings may include GPU initialization.

LLM test: not run (opted out)

[Benchmark result.json](../benchmarks/results/pascal/tesla-p40-20270101-addf4f74.json)

## Rollback

Per INSTALL.md: unbind BDF from `nvidia_rs` → `rmmod nvidia_rs` (+ `nvidia_rs_dma_retention`) → rebind to stock. Clean both windows; production inference stack restored, both cards back at P0. Kernel 7.0 emits `WARNING: Flushing system-wide workqueues will be prohibited in near future` from `nv_rs_rmapi_node_exit` on unload (cosmetic so far).

## Checklist corrections found on this box

1. `nvidia_rs_dma_retention.ko` must be insmodded before `nvidia_rs.ko` on master
(`Unknown symbol nvdriver_pci_*` otherwise).
2. #545 needs `--gpu-node 0=/dev/nvidia-rs-rmapi-gpu0`; the default node fails `cuInit` silently.
3. `gp10x.fw` load fails (-2) yet CUDA passed on #545 — unclear whether it matters on GP102.
4. `driver_bench.py` cannot run in coexistence mode (single-active-driver check).
5. Unload requires the sysfs unbind first; `rmmod` alone reports "Module is in use" with no
open fds.
