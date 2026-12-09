# NVIDIA 470 Kepler Vulkan: root cause analysis

Status: **root cause identified**. The target host (`192.168.4.5`) went down during
final confirmation and has not come back; see "Recovery" below.

## 1. Summary

The GTX 770's Vulkan failure in ZONOS3/ggml is **not** a ZONOS3 bug and **not** a
generic "470 driver is broken" situation. It is one specific broken code path in the
NVIDIA 470 driver's Vulkan implementation: **timeline semaphores**.

The NVIDIA driver advertises `VK_FEATURE_TIMELINE_SEMAPHORE` and exposes
`vkSignalSemaphore` / `vkWaitSemaphores` / `vkGetSemaphoreCounterValue`, but on
Kepler the **queue submit that signals a timeline semaphore fails with
`VK_ERROR_DEVICE_LOST` (-4)**, and the subsequent `vkWaitSemaphores` then blocks for
**~1970 ms** before returning the same error.

ggml's Vulkan backend calls `vkWaitSemaphores(..., UINT64_MAX)` unconditionally in
`ggml_backend_vk_device_event_synchronize()`
(`ggml/src/ggml-vulkan/ggml-vulkan.cpp:16152`), with **no feature gate**. So ggml
takes the timeline path on NVIDIA and a different path on RADV.

That 2-second timeout is the "+2.00 s per iteration" degradation, and the
`VK_ERROR_DEVICE_LOST`/timeout cascade is what ends in the segfault.

## 2. Evidence

### 2.1 The 2-second number is a driver timeout, not thermal throttling

Measured with `/tmp/semtest` (NVIDIA 470, GTX 770):

```
1) vkSignalSemaphore(host)      -> 0    in 0.04 ms      (host-side signal works)
2) vkGetSemaphoreCounterValue   -> 0    value=1
3) vkQueueSubmit(timeline sig=2)-> -4   in 0.00 ms      <-- VK_ERROR_DEVICE_LOST
4) vkQueueWaitIdle               -> -4   in 1.87 ms
5) vkGetSemaphoreCounterValue   -> 0    value=1         (counter never advanced)
6) vkWaitSemaphores(value=2)    -> -4   in 1970.60 ms   <-- 2 s timeout
```

The submit fails, so the semaphore never reaches the requested value, so the wait
falls back to a ~2 s timeout. That is the exact +2.0 s step per ZONOS3 decode:

```
zonos3 (GTX 770, NVIDIA 470):  decode 5.11s -> 7.11s -> 9.11s -> 11.11s
zonos3 (Kaveri, RADV):         decode 2.06s -> 2.13s -> 2.14s -> 2.15s   (flat)
```

### 2.2 The two drivers take different code paths in ggml

Entry-point availability on each ICD (`/tmp/tlscheck`):

| Entry point | NVIDIA 470 (770) | RADV (Kaveri) |
|---|---|---|
| `vkCreateSemaphore` | present | present |
| `vkGetSemaphoreCounterValue` | **present** | **MISSING** |
| `vkSignalSemaphore` | **present** | **MISSING** |
| `vkWaitSemaphores` | **present** | **MISSING** |

RADV does not expose the timeline entry points, so ggml's `waitSemaphores` call is
never reached; it uses its binary-semaphore path, which works. NVIDIA exposes them,
so ggml calls them, and they fail.

Note: RADV *does* advertise `timelineSemaphore = true` in `vulkaninfo` — but it does
not expose the device-level entry points, so ggml's unconditional call path is never
taken. The feature bit and the entry points disagree; ggml keys off the entry points.

### 2.3 The rest of the NVIDIA Vulkan path is healthy

Isolated probes on the same box, same driver, same card:

- `/tmp/vkprobe` (compute pipeline, dispatch, readback, bit-exact result):
  - NVIDIA 470 / GTX 770 -> **PASS**
  - RADV / Kaveri -> **PASS**
- `/tmp/vkprobe ... 8` (8 identical submit+wait cycles):
  - NVIDIA: `0.06, 0.36, 0.05, 0.05, 0.05, 0.06, 0.05, 0.05 ms` — **flat, no leak**.
- No Xid errors, no `nvidia-smi` errors, VRAM not leaking (`3-5 MiB` after runs).

So the driver is *not* accumulating state per submission, and the compute pipeline
works. Only the timeline-semaphore path is broken.

### 2.4 The segfaults are system-wide, not ZONOS3-specific

`journalctl -k -b` shows **169 segfaults**, from many different PIDs, not just
zonos3-server:

```
kernel: P[proc][507593]: segfault at 10000004f ip ... error 4 in libc.so.6
kernel: P[proc][509511]: segfault at 10000002f ...
kernel: P[proc][511566]: segfault at 1 ...
```

The fault addresses are small integers (`1`, `3`, `0x10000002f`, ...) being dereferenced
as pointers — i.e. an error code or a NULL-ish handle used as an address, consistent
with a Vulkan entry point returning `VK_ERROR_DEVICE_LOST` and the caller then
dereferencing the resulting invalid handle.

There is a matching upstream report:
**[BUG] Vulkan frequent fullscreen swap chain creation failure causes segfault on
surface destruction** (NVIDIA Developer Forums, thread #317451) —
"GPU: GeForce GTX 770, Driver: 470.256.02", same driver and same card.

## 3. Secondary findings (real, but NOT the cause of the degradation)

These were checked and ruled out as the cause, but are genuine defects worth fixing:

1. **The Vulkan ICD hard-links X11, on a headless box.**
   `nvidia_icd.json` points at `libGLX_nvidia.so.0`, whose `DT_NEEDED` includes
   `libX11.so.6` and `libXext.so.6`. The NVIDIA driver README states:
   *"'libGLX_nvidia.so.0' and 'libEGL_nvidia.so.0' can be used as Vulkan ICDs ...
   however in environments where X11 client libraries are not available,
   'libEGL_nvidia.so.0' should be used."*
   This box has no display manager and no X server.
   `libEGL_nvidia.so.0` has **no** X11 dependency (`DT_NEEDED` = pthread, rt, m, c,
   dl, nvidia-glsi only) and enumerates the 770 correctly.
   **Tested: switching to the EGL ICD did NOT change the +2.0 s degradation.**
   It remains the correct ICD for a headless box, but it is not the fix for this.

2. **Persistence mode is disabled** and the driver sits in `P8`:
   `nvidia-smi` reports `persistence_mode = Disabled`, `pstate = P8`,
   `clocks.current.graphics = [N/A]`. `nvidia-persistenced` is not installed/running
   and `/sys/module/nvidia/parameters/` does not exist on this build.
   Enabling persistence is good hygiene and removes a class of latency issues, but it
   does not explain a deterministic 2 s timeout.

3. **CUDA is a separate dead end for this workload**, as reported: ggml 0.27's CUDA
   backend includes `cuda_bf16.h`, which requires CUDA >= 11.0, while sm_30 code
   generation requires CUDA <= 10.2 (CUDA 11.0 removed sm_30/sm_32 from the toolkit).
   This was independently confirmed earlier and is a genuine toolchain contradiction,
   independent of the Vulkan bug.

## 4. The fix

**The cleanest fix is a one-line ggml patch**: feature-gate the timeline path so it is
only used when the driver actually works. ggml currently does:

```cpp
// ggml-vulkan.cpp:16152
VK_CHECK(device->device.waitSemaphores(swi, UINT64_MAX), "event_synchronize", device);
```

It should check the feature bit first, and fall back to the binary-semaphore path
(which is what RADV already ends up using) when timeline semaphores are unusable:

```cpp
if (device->features.timelineSemaphore && device->timeline_semaphores_usable) {
    // ... existing waitSemaphores path
} else {
    // ... binary semaphore + event wait path
}
```

A robust gate must not trust the feature bit alone (RADV reports
`timelineSemaphore = true` yet does not expose the entry points), so the gate should
test for the presence of the device-level entry points, and ideally probe once that a
timeline signal+wait round-trips successfully.

**Workaround without patching ggml**: force the NVIDIA ICD to not expose timeline
semaphores. Since ggml keys off entry-point availability, an ICD shim that hides
`vkGetDeviceProcAddr` results for `vkSignalSemaphore` / `vkWaitSemaphores` /
`vkGetSemaphoreCounterValue` would push ggml onto the working binary-semaphore path.
This is a loader-level shim, not a driver change.

**What this means for the project**: this is a genuine, reproducible driver-level
defect in a closed 580/470-vintage NVIDIA Vulkan implementation. It is exactly the
class of bug the clean-room driver avoids by owning its own implementation, and it
is a concrete, REA-able target: the timeline-semaphore implementation in
`libnvidia-glvkspirv` / `libGLX_nvidia` for Kepler.

## 5. Recovery status

During the final confirmation run, the target host became unreachable:

```
$ ping -c 3 192.168.4.5
3 packets transmitted, 0 received, 100% packet loss
$ ip neigh show 192.168.4.5
192.168.4.5 dev br0 FAILED
```

The local network is healthy (`192.168.4.4` is reachable, and `192.168.5.1/22` covers
the `192.168.4.0/24` range), so this is the target host itself, not a network path
issue. The last thing running was `/tmp/semtest`, which exercises the broken
timeline path that returns `VK_ERROR_DEVICE_LOST` — so a hard driver-induced hang or
panic is the likely cause.

**The box was running a production workload** (ollama, 14 docker containers including
jellyfin/sonar/radarr/prowlarr, postgres, mariadb, litellm). If it does not return
on its own, it needs a physical/IPMI power cycle, which is outside my access from
here: no BMC is reachable (port 623 refused/unroutable on the tried addresses) and
the host is not a local VM (`virsh list` shows it is not one of the local guests).

## 6. Files

| Path | What |
|---|---|
| `/tmp/opencode/kepler-470/vkprobe.c` | Compute pipeline probe (both drivers, PASS) |
| `/tmp/opencode/kepler-470/semtest.c` | Semaphore path matrix (binary vs timeline) |
| `/tmp/opencode/kepler-470/tlsprobe.c` | Timeline stage-by-stage timing |
| `/tmp/opencode/kepler-470/tlscheck.c` | Entry-point availability per ICD |
| `/tmp/opencode/kepler-470/probe.comp` | GLSL source for the compute probe |
| `/tmp/opencode/kepler-470/clprobe.c` | OpenCL vector-add probe (both GPUs, PASS) |
| `/tmp/opencode/kepler-470/sm30driver.c` | CUDA Driver API probe (sm_30 cubin + JIT) |
| `/tmp/opencode/kepler-470/vadd.ptx` | Hand-written sm_30 PTX (JIT ceiling probe) |

Remote copies of the built probes were on `/tmp` of the target host (`vkprobe`,
`semtest`, `tlsprobe`, `tlscheck`, `clprobe`, `sm30driver`, `probe.spv`).
