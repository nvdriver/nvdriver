# Field Report: NVIDIA Quadro K4200 (`GK104GL`, `10de:11b4`)

Bare-metal and VFIO validation notes for clean-room Kepler (`GK104`) support in `nvdriver` (`nvidia_rs.ko` + standalone `nvidia_rs_kepler_drm.ko`). All observations below come from a single card (`N=1`) and have not been independently reproduced. They are marked `[R]` for replacement-driver hardware execution (`nvidia_rs`), which is kept separate from `[O]` observed original-driver behaviour (AGENTS.md §1). This report contains no `[O]` results.

> **Status on `master`:** `experimental_kepler` is currently **reserved and not yet active** on `master` (Kepler startup returns `-EOPNOTSUPP` regardless of its value), and `nvidia_rs_kepler_drm.ko` is **not yet built by `master`'s `kernel-open/Kbuild`** (proposed in draft PR #5550). All `[R]` hardware results below were captured on development branch `feat/kepler-gk104` (commit `418b3167`; refs #5).

## 1. Hardware & Software Stack (`N=1`)
- **GPU:** `[R]` NVIDIA Quadro K4200 (`GK104GL`, PCI ID `10de:11b4`, 4 GiB GDDR5, `sm_30`, 7 SMs / 1344 CUDA cores, 4 GPCs, TPC masks `[2, 2, 2, 1]`).
- **Kernel:** `[R]` Linux `7.0.0-48-generic` (standalone `nvidia_rs_kepler_drm.o` and `kepler_aux.o` compile cleanly on `7.0.0-56-generic` headers; requires `CONFIG_DRM`, `CONFIG_DRM_KMS_HELPER`, `CONFIG_DRM_GEM_SHMEM_HELPER`, `CONFIG_AUXILIARY_BUS`, and Linux `>= 6.3`).
- **Userspace:** `[R]` Unmodified NVIDIA R470 (`470.256.02`) / CUDA 11.4 userspace (`libcuda.so`, `nvidia-smi`, CUDA `deviceQuery`, `bandwidthTest`).

## 2. Observed Capabilities (`[R]`, `N=1`)
- **Compute & UVM:**
  - Full `#![no_std]` Rust channel/PFIFO/GR initialization (`FECS` `0x409c24 = 0x000f_0001` with `FECS_E_BAD_FWMTHD` capture before ack and `0x400144` GRFIFO unstall).
  - Unmodified CUDA 11.4 compute and UVM (`/dev/nvidia-rs-uvm` with `uvm_sysfs_compat=1`, major-195 compat device nodes).
  - Measured throughput at VBIOS POST boot clocks (`pstate 07`: `324 MHz` core / `648 MT/s` GDDR5): ~`7.7–8.3 GB/s` synchronized 4 MiB DtoD, ~`4.2 GB/s` pinned async HtoD+DtoH.
- **Telemetry:**
  - `nvidia-smi` and `/sys/class/hwmon` report GPU temperature (`+97.0 °C` slowdown / `+102.0 °C` shutdown thresholds in the K4200 capture) and power-limit envelope (`100 / 110 / 130 W`).
- **Standalone KMS / `fbdev` Display (`nvidia_rs_kepler_drm.ko`, draft PR #5550 — not yet in `master`'s build):**
  - DisplayPort (4-lane HBR) link training and DVI-I digital (TMDS) output driven from VBIOS DCB/script tables (`gk104_vbios_script.rs`).
  - 10 s hotplug polling detects DP/DVI disconnect/reconnect, DP lane loss, monitor power cycling, and EDID changes during idle or active compute.
  - BAR1 write-combined console copies (~`2.5–2.9 ms` @ `1920x1200`) with identity PTEs preserved while CUDA compute is open.
  - Beam-scanline phase-locked vblank hrtimer (~`59.95 Hz`) with double-buffered EVO core-channel page flips (`CRC` verified `<= 2` distinct alternating frames idle and under concurrent compute).
  - Device-level PM suspend/resume (`pm_test=devices`) disables DRM/console cleanly and relights DP on resume.

## 3. Known Limitations & Operational Requirements
- **Pre-POST required:** Native cold-boot VBIOS `devinit` POST is not yet implemented. Bare-metal cards must be POSTed by motherboard BIOS/UEFI GOP (or pre-POSTed in VFIO guests). Un-POSTed cards fail probe cleanly with `-ENODEV` unless overridden.
- **Never unbind live `nouveau` console:** Runtime unbinding of `nouveau` while attached to fbcon can oops the host kernel. Blacklist `nouveau` and reboot when switching drivers on bare metal.
- **Boot clocks only (`pstate 07`):** Native GK104 P-state reclocking and closed-loop thermal/fan control are not yet implemented; do not leave higher P-states forced unattended.
- **Single GPU / single active head:** Second Kepler GPU returns `-EBUSY`; dual simultaneous active heads are not yet enabled.
- **No 3D/media acceleration or real S3 power-loss resume:** OpenGL/Vulkan/VDPAU/NVENC userspace libraries and real ACPI S3 re-POST are out of scope for this milestone.
- **Quadro K5000 (`10de:11ba`), GK106, GK107:** Unverified on silicon (`N=0`). Do not extrapolate K4200 fixed topology/power values to other GK10x boards.

## 4. Open Upstream Coordination Items
- Full per-GPC/TPC/ROP sub-unit PGRAPH trap decoding in `gk104_irq_service`.
- Dedicated `FbGeometry` L2 slice decoder reading `0x17e8dc` bits `31:28` with a GK104 capture.
- Native `devinit` cold-POST and real S3 resume support.
