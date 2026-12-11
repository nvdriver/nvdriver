# NVIDIA Vulkan on Kepler: NVK works, the proprietary driver does not

Date: 2026-12-10
Host: `amdsrv`, `192.168.4.5`, Ubuntu 24.04.2, kernel `6.8.0-58-generic`, bare metal.
Card: GeForce GTX 770, GK104, compute capability 3.0 (sm_30).

## The result in one table

| Stack on the GTX 770 | Vulkan device | Compute correctness | ZONOS3 ZAC decode | Growth |
|---|---|---|---|---|
| NVIDIA proprietary 470.256.02 | `NVIDIA GeForce GTX 770` | **4/10 correct, 6 dispatches silently dropped** | 5.11 s, 7.11 s, 9.11 s, 11.12 s | **+2.00 s/iteration** |
| **Mesa NVK 25.2.8 + nouveau** | `GeForce GTX 770 (NVK GK104)` | **12/12 correct** | 31.73 s, 31.74 s, 31.80 s, 31.81 s | **flat** |
| AMD Kaveri / RADV (control) | `AMD Radeon R7 Graphics (RADV KAVERI)` | 8/8 correct | 2.11 s, 2.11 s, 2.13 s, 2.18 s | flat |

The proprietary driver is not just slow on this card, it is **wrong**: it drops
compute dispatches while reporting success. NVK on the same card, same host,
same workload, is **correct and stable**. The +2 s per iteration is a symptom
of wrong results, not a driver wait.

## How to switch the GTX 770 to NVK

Kepler needs no signed firmware under nouveau, so this is a configuration
change, not new driver code.

```sh
# 1. Let nouveau own the card. The nvidia modules must not claim it.
sudo modprobe -r nvidia_uvm nvidia_modeset nvidia_drm nvidia

# 2. nouveau's dependencies must be loaded first on this kernel.
#    drm_gpuvm must export drm_gpuva_* and mxm-wmi must be present, or
#    insmod nouveau fails with "Unknown symbol in module".
sudo modprobe drm_gpuvm
sudo modprobe mxm-wmi
sudo insmod "$(modinfo -F filename nouveau)"     # modprobe nouveau fails on this host

# 3. Use NVK rather than the proprietary ICD.
export VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/nouveau_icd.json
```

`modprobe nouveau` fails on this host with
`could not find module by name='off'`. That is a kmod alias-expansion quirk
unrelated to nouveau; `insmod` with the real path works.

Note: nouveau becomes the primary console framebuffer device
(`fb0: nouveaudrmfb frame buffer device`), so it cannot be unloaded without a
reboot. Plan the switch accordingly.

### Verification

```sh
# NVK enumerates the card
VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/nouveau_icd.json vulkaninfo --summary
#   deviceName = GeForce GTX 770 (NVK GK104)
#   apiVersion = 1.2.318

# and computes correctly
VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/nouveau_icd.json \
    ./execprobe 0x10de 0x1184 12
#   12/12 correct
```

## Why NVK is slow here, and whether that matters

NVK is correct but 15x slower than the Kaveri on this workload (RTF 20.7 vs
1.38). The reasons are visible in ggml's own device report:

```
GTX 770 / NVK:   warp size: 32 | shared memory: 49152 | int dot: 0 | matrix cores: none
Kaveri / RADV:  warp size: 64 | shared memory: 65536 | int dot: 0 | matrix cores: none
```

Kepler has 32-wide subgroups and 48 KiB of shared memory per workgroup versus
the Kaveri's 64 and 64 KiB. ggml's flash-attention tuning branches on exactly
these (`get_fa_tuning_params_scalar`): a 32-wide subgroup disables the
row-split path and halves the usable workgroup width, and the smaller shared
memory budget caps the tile sizes. The flash-attention path is what the ZAC
decoder spends its time in.

So: **NVK makes the GTX 770 correct, not fast.** For ZONOS3 the Kaveri remains
the right device.

## Recommendation for this host

- **Vulkan workload: use the AMD Kaveri (RADV).** Correct, flat, faster than
  realtime, and it leaves the 770 free.
- **NVIDIA Vulkan on the 770: only via NVK**, if it is needed at all, accepting
  the performance cost.
- **Keep the proprietary driver for CUDA only.** sm_30 CUDA is correct on the
  470 driver (bit-exact, measured, both the cubin and the PTX JIT paths), and
  CUDA 10.2 is the ceiling anyway.

## What this says about the project

The proprietary 470 driver's Vulkan compute path is broken on Kepler, while its
CUDA and OpenCL compute paths on the same card are correct. That is a
driver-specific defect in one API, on one architecture, in a driver that
nobody maintains any more.

It is also a precise, REA-able target: the Vulkan dispatch path in
`libGLX_nvidia.so.0`/`libnvidia-glvkspirv.so.470.256.02` drops work on Kepler
while the equivalent CUDA path in `libcuda.so.470.256.02` does not. The 470
module itself is unstripped with 38,640 `_nv*rm` symbols and analyses cleanly,
so the same workflow used for the rest of this repository applies.

Two further points for the clean-room driver:

1. **A driver that reports success while dropping work is worse than one that
   errors.** The failure was invisible: `vkQueueSubmit` returned `VK_SUCCESS`,
   `vkWaitForFences` returned `VK_SUCCESS`, and the output buffer was
   untouched. A clean-room implementation must make that state observable.
2. **The JIT ceiling and the dispatch bug are separate defects.** The embedded
   JIT accepts PTX ISA up to 7.4 and rejects 7.5+; that is a *feature* limit.
   The dispatch drop is a *correctness* bug. Both are worth fixing, and neither
   is what caused the original ZONOS3 degradation (see the corrections in
   `KEPLER_VULKAN_ROOTCAUSE.md`).

## Files

| Path | What |
|---|---|
| `analysis/closed-driver-470/probes/execprobe.c` | correctness check (dispatch + readback + compare) |
| `analysis/closed-driver-470/probes/coherency.c` + `marker.comp` | classifies a failure as dispatch-missing vs coherency |
| `docs/KEPLER_VULKAN_ROOTCAUSE.md` | full root-cause analysis, with the corrections |
| `docs/INCIDENT-amdsrv-2026-12-09.md` | first incident (my unbounded wait) |
| `docs/INCIDENT-amdsrv-2026-12-09-nvidia-deadlock.md` | second incident (driver deadlock on close) |
