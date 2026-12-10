# Root cause: the NVIDIA 470 Kepler Vulkan driver silently drops compute dispatches

Date: 2026-12-10
Host: `amdsrv`, `192.168.4.5`, Ubuntu 24.04.2, kernel `6.8.0-58-generic`, bare metal.
Card: GeForce GTX 770, GK104, compute capability 3.0 (sm_30), driver 470.256.02.
Control: AMD Radeon R7 Graphics (Kaveri, gfx7), RADV, Mesa 25.2.8.

## Summary

The GTX 770's Vulkan compute path **silently fails to execute**. A dispatch that
is submitted and successfully signalled by the fence leaves the output buffer
untouched. No error is reported: `vkQueueSubmit` returns `VK_SUCCESS`,
`vkWaitForFences` returns `VK_SUCCESS`, and the buffer still holds its
pre-dispatch contents.

This is the true root cause of the ZONOS3 symptoms:

- every ZAC decode produces wrong results, so ggml's numerics are garbage;
- the decode time grows by exactly 2.00 s per iteration (5.11, 7.11, 9.11,
  11.11 s) because the workload falls into progressively worse fallbacks;
- the process eventually segfaults, because the downstream code is handling
  garbage data.

The same workload on RADV is flat (2.06, 2.06, 2.07, 2.12 s) and stable.

**The NVIDIA proprietary Vulkan driver for Kepler is broken. This is not a ggml
bug and not a ZONOS3 bug.** It is also not fixed by the timeline-semaphore
gating, by persistence mode, or by the EGL ICD.

## Evidence

### 1. The dispatch is dropped, and the failure is classified

`/tmp/coherency` writes `v[0] = INPUT` from the host, dispatches a shader that
computes `v[1] = v[0] + 1` and writes the marker `v[2] = 0xA5A5A5A5`, then reads
the buffer back. The three outcomes separate the failure modes:

```
NVIDIA 470 / GTX 770:
  iter  0: v[0]=12345678 v[1]=12345679 v[2]=a5a5a5a5 -> correct
  iter  1: v[0]=12345678 v[1]=00000000 v[2]=00000000 -> DISPATCH MISSING
  iter  2: v[0]=12345678 v[1]=00000000 v[2]=00000000 -> DISPATCH MISSING
  iter  3: v[0]=12345678 v[1]=00000000 v[2]=00000000 -> DISPATCH MISSING
  iter  4: v[0]=12345678 v[1]=12345679 v[2]=a5a5a5a5 -> correct
  ...
  correct=4 dispatch_missing=6 host_to_dev_broken=0 dev_to_host_broken=0
```

**Host-to-device coherency: 0 failures. Device-to-host coherency: 0 failures.
The dispatch itself simply does not happen**, even though the fence signals
success.

### 2. A plain correctness check shows the same thing

`/tmp/execprobe` runs the same 8 dispatch+readback cycles and compares against
the expected values:

```
NVIDIA 470 / GTX 770:  iter 0 correct, 1 WRONG, 2 correct, 3 WRONG,
                       4 WRONG, 5 WRONG, 6 correct, 7 WRONG
                       -> GPU COMPUTE IS BROKEN on this device
RADV      / Kaveri  :  8/8 correct
                       -> GPU compute correct on this device
```

### 3. Everything around the dispatch is healthy

These were all measured on the same host, same driver, same card:

| Probe | Result |
|---|---|
| Plain submit + fence, 8 cycles | flat, 0.05-0.36 ms |
| 16 dispatches in one submit | flat, 0.01 ms |
| Buffer copy only | flat, 0.00-0.01 ms |
| Allocate + free a 32 MiB device-local buffer, 10 cycles | flat, 1.5 ms alloc / 0.56 ms free |
| Compute pipeline compile + destroy, 10 cycles | flat, 0.25-0.30 ms |
| PTX JIT ceiling | PTX ISA <= 7.4 accepted, >= 7.5 rejected |
| OpenCL 3.0 vector-add | **PASS**, 8 CUs, bit-exact |
| CUDA sm_30 cubin (prebuilt) | **PASS**, bit-exact |
| CUDA sm_30 PTX JIT (ISA <= 7.4) | **PASS**, bit-exact |

So the driver is not leaking, not slow, not failing allocations, and the
**compute path works correctly through OpenCL and CUDA**. The defect is specific
to the **Vulkan compute dispatch path** on this Kepler card.

### 4. Things that were tried and did **not** fix it

| Attempt | Result |
|---|---|
| Switch the Vulkan ICD from `libGLX_nvidia.so.0` to `libEGL_nvidia.so.0` | no change (and the EGL ICD is the correct choice on a headless box anyway) |
| `nvidia-smi -pm 1` (enable persistence mode) | no change; still 8/10 wrong |
| ggml timeline-semaphore gate (capability based) | gate fires correctly, degradation unchanged |
| ggml timeline-semaphore gate (driver-identity based) | gate fires correctly, degradation unchanged |
| ggml: keep timeline semaphores out of the submit entirely | degradation unchanged |

## Corrections to earlier conclusions in this investigation

Two earlier conclusions were wrong and are corrected here.

1. **"The +2 s per iteration is a timeline-semaphore problem."** Wrong. The
   timeline-semaphore submit does fail with `VK_ERROR_DEVICE_LOST` on this
   driver, and the driver's cleanup path can deadlock the host when it is
   exercised (see `INCIDENT-amdsrv-2026-12-09-nvidia-deadlock.md`), but that is a
   **separate** defect. Gating timeline semaphores away removes the deadlock
   risk and leaves the +2 s degradation completely unchanged.

2. **"The driver accumulates state per submission."** Wrong. Repeated submits,
   batched dispatches, allocations and pipeline compiles are all flat.

The general lesson: the 2.00 s figure was treated as a timeout signature and it
is not. The degradation is a *consequence* of wrong results, not a driver wait.

## Recommendation

**Do not use the NVIDIA proprietary Vulkan path on this card.** Use the AMD
Kaveri for Vulkan:

| | Kaveri / RADV | GTX 770 / NVIDIA 470 |
|---|---|---|
| Vulkan | 1.3, conformant, results correct | compute results silently wrong |
| ZONOS3 decode | 2.06 s, flat, stable | 5.11 s, +2 s/iteration, segfaults |
| OpenCL | 3.0 via Rusticl, bit-exact | 3.0 via NVIDIA, bit-exact |
| CUDA | n/a | sm_30 works, bit-exact |

Keep the NVIDIA driver for **CUDA only** (sm_30 works correctly, measured), and
use the Kaveri for Vulkan. Do not enable persistence-mode-dependent behaviour
and do not run ZONOS3 with `ZONOS3_VK_DEVICE=0` on the proprietary driver.

For NVIDIA Vulkan on Kepler to work, it has to come from a different
implementation: **NVK** (Mesa's open-source NVIDIA Vulkan driver) supports Kepler
and is Vulkan 1.2 conformant as of Mesa 25.2, and **nouveau** supports manual
reclocking on Kepler, which the proprietary driver does not expose usefully.
That is a configuration change, not new driver code, and it is the path worth
taking if NVIDIA Vulkan on this card is actually needed.

The clean-room driver project remains the only route to NVIDIA Vulkan on Kepler
with a *correct* implementation under our control, and the defect found here is
a concrete, REA-able target: the Vulkan dispatch path in the 470 driver drops
work on Kepler while the equivalent CUDA and OpenCL paths do not.

## Reproduction

Probes in `analysis/closed-driver-470/probes/`:

```sh
# build and run against the NVIDIA card
gcc -O2 -o coherency  probes/coherency.c -ldl
glslangValidator -V probes/marker.comp -o marker.spv
./coherency 0x10de 0x1184 10      # expect DISPATCH MISSING on NVIDIA, correct on RADV

gcc -O2 -o execprobe probes/execprobe.c -ldl
./execprobe 0x10de 0x1184 8        # expect "GPU COMPUTE IS BROKEN"
./execprobe 0x1002 0x1313 8        # control: expect correct
```

`coherency.c` and `marker.comp` are the pair that classifies the failure;
`execprobe.c` is the simpler correctness check.
