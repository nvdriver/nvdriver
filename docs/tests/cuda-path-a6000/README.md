# CUDA path verification on nvidia_rs — RTX A6000 (oldbox)

Date: 2026-12-19. Host `oldbox`, Gentoo, kernel 7.3.9-gentoo, AMD RX 7900 XT +
NVIDIA RTX A6000 (`0000:0e:00.0`). Kernel module: `nvidia_rs` 0.3.2 installed via
`install.sh` at `/lib/modules/7.3.9-gentoo/updates/nvdriver/` (clean-room Rust,
/proc/driver/nvidia/version reports 580.178.04). Userspace: nvidia-smi 620.85.02,
CUDA toolkit 13.5 (nvcc V13.5.37). Strata engine 0.1.84-linux-x86_64-cuda-cuda13
was serving on the same GPU during the run (PID 9846, ~17 GiB resident).

## What it verifies

- `test_cuda.cu`: CUDA runtime device enumeration and properties (cudaGetDeviceCount,
  cudaGetDeviceProperties, runtime/driver versions), a saxpy kernel launch over 1 MiB
  of device memory with value check, and UVM managed memory (cudaMallocManaged) with a
  kernel running over it — exercising the RM, FIFO and UVM paths of nvidia_rs.
- `test_cublas.cu`: cuBLAS `cublasSgemm` 64x64x64 against a CPU reference, checking
  the library's kernel launch and device memory path end to end.

## How to run

```sh
nvcc -O2 -arch=sm_86 test_cuda.cu -o test_cuda
nvcc -O2 -arch=sm_86 test_cublas.cu -o test_cublas -lcublas
./test_cuda   # expect exit 0, "ALL PASS"
./test_cublas # expect exit 0, "PASS"
```

## Expected result

Both programs exit 0. test_cuda prints device properties for the A6000
(compute 8.6, 84 SMs, 45456 MiB, ECC on) and PASS for saxpy and UVM managed memory.
test_cublas prints PASS with a small relative error against the CPU reference.

## Measured result (2026-12-19, copied from output)

`test_cuda` (exit 0):

```
device count: 1
name=NVIDIA RTX A6000 compute=8.6 SMs=84 globalMem=45456MiB busWidth=384 ECC=1
runtime=13050 driver=13050 concurrentKernels=1 asyncEngineCount=2
saxpy kernel: PASS (x[0]=0.7470588 y[0]=1.494118 expect 1.494118)
UVM managed memory + kernel: PASS
ALL PASS
```

`test_cublas` (exit 0):

```
cublasSgemm 64x64x64 vs CPU reference: PASS (max rel err 1.8e-07)
PASS
```

dmesg during the run showed `nvidia_rs 0000:0e:00.0: ga10x: UVM page directory` and
`UVM page tables at teardown` lines from the test process, confirming the UVM path
was exercised. No D-state processes afterwards; `/proc/sys/kernel/tainted` = 4160
(OOT + unsigned module only, no oops bits).

## Deeper parity checks (same day, same host)

- `tools/vm/ga10x_cuda_smoke.py` (bare metal, driver API via libcuda.so.1):
  **7/7 lanes + 2-process, `GA10X_CUDA_SMOKE_PASS`, exit 0** — device identity,
  vec-add + D2D event timing, atomics, pinned async, UVM managed, CUDA graphs,
  VMM, multiproc.
- Offline table check `cd src/nvidia && cargo test --test stock_capture_controls`:
  **2/2 ok**.
- `tools/ioctl_capture/replay_live.sh` (live replay gate, nvidia_rs loaded, no
  driver swap): all three workloads exited 0 (`nvidia-smi -L`, `nvidia-smi`,
  `cuda-basic`). First run rc=1 against the empty committed baseline; the
  divergences are the known classes documented in
  `docs/FIELD-REPORT-rtx-4090-ad102-620-r13-2.md` (0xc639 SMC-session alloc,
  desktop-active 0x2080018e NVML queries) plus GA102-specific class swaps
  (0xc9c0/0xc7c0, 0x503c, uvm nr=70) against the AD107/620.73.04 golden.
  The user accepted them: `replay_live.sh --update` wrote
  `captures/baseline/{nvidia-smi-L,nvidia-smi,cuda-basic}.json` (local, gitignored
  per .gitignore line 34), and the verification run returned **gate_rc=0 with
  0 new divergences** on all three workloads.
- `tools/vm/ga10x_core_parity.py`: **skipped by user decision** — it refuses
  bare metal (no `hypervisor` cpu flag) because its rc_ lane fires an
  illegal-address fault and needs a disposable VFIO guest, which on this host
  would take the A6000 away from the running Strata server.
- Post-run health: Strata (PID 9846) alive, taint unchanged at 4160, no D-state
  wedges, no new error lines in dmesg.
