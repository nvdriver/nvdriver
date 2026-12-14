# RTX 3070 LHR GA104: paired VFIO CUDA smoke

## Scope

One physical MSI GeForce RTX 3070 LHR, PCI ID `10de:2488`, subsystem `1462:3909`, 8 GiB, tested on 2026-12-14. The host booted the GPU and its audio function directly into `vfio-pci`; separate disposable QEMU/KVM guests ran the stock and Rust drivers in that order. These are physical GPU results in guests, not bare-metal display or stability validation.

- Host and guest kernel: Ubuntu `7.0.0-48-generic`.
- Stock driver, NVIDIA userspace and GSP firmware: `580.196.07`.
- Rust driver: commit `a673369611de9fa49314579ff72f327b41150860` (base `cb9e2f66e0424651cd6b436fa664f2159b266a4e` plus test-only PR #1526), module SHA-256 `74c02cb42706878765d56ecf815c8447892a9c762de2bf9b4a17d35d67fb1b90`, `driver_version=580.196.07`.
- Both guests used `--rombar-off`, 4 GiB RAM, the same host kernel/userspace and `tools/vm/ga10x_cuda_smoke.py`.
- Before GPU use, `tools/validate_all.sh` returned success with 2,642 Cargo tests and both software guest checks passing. Optional reference-input checks and the strict parity ledger were skipped because their inputs were unavailable. The empty-target live control passed.

## Observed results

Both guests returned `NV_RS_VFIO_RUN_END rc=0`, `NV_RS_VFIO_RMMOD_OK` and the runner's `clean_unload=true`. The stock guest reported 7,840 MiB CUDA memory; the Rust guest reported 7,820 MiB. Both identified the device as `sm_86` and passed the following smoke checks:

| Check | Stock | Rust |
|---|---|---|
| Vector add, D2D copy and event | OK | OK |
| Global atomic sum, 16,384 elements | OK | OK |
| Pinned host asynchronous transfer | OK | OK |
| Managed memory, 1,024 elements | OK | OK |
| CUDA graph, 2,048 elements | OK | OK |
| Virtual memory management | OK, 2,048 KiB granularity | OK, 2,048 KiB granularity |
| Concurrent two-process compute | OK | OK |

Both printed `GA10X_CUDA_SMOKE_PASS`. The Rust log also contained `rt UVM cmd=0x4b rc=0 rmStatus=0x10006` lines; the smoke checks still passed. These lines are reported without assigning a cause.

The vector/event timing is a single small smoke measurement, not a performance benchmark. LLM inference throughput, graphics, display output, video engines, long-running stability and cold GPU POST were not tested. After the guests exited, the host was booted normally and the stock driver and its model service were verified.
