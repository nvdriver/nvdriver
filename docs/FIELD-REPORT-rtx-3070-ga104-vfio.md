# Field report: GeForce RTX 3070 (GA104, `10de:2484`) in a VFIO guest, Linux 7.0: GSP-RM `580.196.07`, nvdriver vs stock on the same VM — compute parity, first GA104 display output, one scanout divergence (fixed by #1964), and a Wayland run

Status: **observed on physical silicon, 2026-12-26.** Bare `master` `b7d1ad33` (`v0.4.0-1217-gb7d1ad33`), no PRs stacked; the [PR #1964 section](#pr-1964-efa023ac-scanout-fix-and-wayland) used that PR's head `efa023ac`. nvdriver and the stock open kernel module ran one after the other on the same card, in the same disposable VM, with the same userspace and GSP-RM firmware.

`[O]` = observed on this hardware. `[A]` = inferred, not measured. `F-0x` are local reference numbers for follow-up comments.

Redacted: hostname, user names, local paths, LAN addresses, GPU UUID, serial numbers, monitor serial.

### GPU
- GeForce RTX 3070 (**GA104**, `10de:2484`, rev a1), MSI subsystem `1462:3903`, GPU part number `2484-300-A1`, 8 GiB GDDR6.
- VBIOS `94.04.25.40.C5`. InfoROM image `G001.0000.03.03`. `PMC_BOOT_0` `b74000a1`.
- BAR0 16 MiB, **BAR1 256 MiB** (no Resizable BAR), BAR3 32 MiB.
- Host `reset_method`: `flr bus`.

### Test environment
- **Host:** AMD Ryzen 9 3900X, 31 GiB RAM, Kubuntu 26.04, kernel `7.0.0-56-generic`. AMD-Vi on; the GPU's two functions (`0a:00.0` VGA, `0a:00.1` HDA) are alone in their IOMMU group and were both passed through.
  - The host desktop runs on a second GPU (RX 5700 XT). The host's stock `nvidia` 620.73.04 drives this card normally; libvirt detached it to `vfio-pci` for the test (`managed='yes'`).
- **Guest:** libvirt 12.0.0 / QEMU 10.2.1 / KVM, q35, OVMF 2025.11 (Secure Boot off), 8 vCPUs, 12 GiB. Ubuntu 26.04 server cloud image, kernel `7.0.0-48-generic`. No emulated display device.
  - nvdriver reports `ga10x: sysinfo (hypervisor, passthru, ...) 3 1 808629c0 0` and `ACPI sysinfo: primary=1`.
- **nvdriver:** `master` `b7d1ad33`, `make modules` against the guest's `7.0.0-48-generic` headers, rustc 1.100.0 (rustup, `rust-toolchain.toml`).
  - Installed with `AUTO_TUNE=0 AUTOLOAD=0 MODPROBE_ARGS="pci_target=0000:04:00.0 runtime_engines=1 driver_version=580.196.07" ./install.sh` (trial mode; stock modules blacklisted in the guest only for that boot, then the VM rebooted so nvdriver got a reset card).
  - `nvidia_rs.ko` sha256 `fb4f62cbbf013189b976ffa3d6a64076a5a826d01b5dbe8a1b0bf6d21f470bcb`, srcversion `09D80AC1FA3788B7983CCD2`.
  - Loaded: `nvidia_rs`, `nvidia_rs_modeset`, `nvidia_rs_drm` (`modeset=1`), `nvidia_rs_modeset_bridge`, `nvidia_rs_uvm_bridge` (Stage 2 display; no stock module).
- **GSP-RM firmware:** `nvidia/580.196.07/gsp_ga10x.bin` from Ubuntu `nvidia-firmware-580-580.196.07`, sha256 `54fab98e1ceb4778564712c5146d0d9313725c96e46240d909becaafb449031f` (same file as the RTX 3060 GA104 report).
- **Userspace / stock baseline:** Ubuntu `nvidia-driver-580-open 580.196.07-0ubuntu0.26.04.1` (DKMS), CUDA 13.0 driver API. PyTorch 2.16.0+cu132 for the stress test, llama.cpp `22089e2be` (CUDA backend) for the LLM benchmark.
- **Run order:** stock compute → reboot with stock blacklisted → nvdriver compute → nvdriver display → reboot to stock → stock display.

### Offline gate `[O]`
- `make modules`: PASS. `tools/check_kernel_module.py`: `"passed": true`, `largest_stack: 1008`, `ibt_gate_enforced: false` (Ubuntu generic kernel).
- `cargo test --workspace --lib`: **5115 passed, 0 failed**.
- `tools/install_preflight.py`: only warning `Secure Boot state unknown` (EFI vars not readable in the guest; Secure Boot is off in the guest firmware).

### Bring-up `[O]`
- [x] Module loads and binds the GPU; first-open bring-up on a card reset by a VM reboot (`WPR2 hi 0` at entry).
- [x] FWSEC-FRTS result 0, booter-load halted cleanly, **`GSP-RM up` 0x47e = 1150 ms after booter-load, result 0**.
- [x] BAR1 static and dynamic round trip checks pass (`6a102b1a`/`51de0ba1`).
- [x] `nvidia-smi` works directly (no namespace launcher needed in this guest): `580.196.07`, `8192 MiB`, `240 W` cap.
- [x] Host stayed clean through every VM run (`/proc/sys/kernel/tainted` unchanged, no AER/IOMMU faults logged).

### Compute: nvdriver vs stock, same VM, same card `[O]`

| Workload | Stock 580.196.07 | nvdriver | Δ |
|---|---:|---:|---:|
| FP16 GEMM 8192³ + FP32 GEMM 4096³, bit-exact vs reference, 4 min (2 min steady) | 41.13 TFLOPS | 41.02 TFLOPS | −0.3 % |
| … power / SM clock / mem clock (steady) | 233.0 W / 1948 / 6801 MHz | 232.3 W / 1939 / 6800 MHz | ≈ |
| … temperature steady / max | 72.9 / 75 °C | 74.1 / 75 °C | ≈ |
| … verification errors | 0 / 10,260 | 0 / 10,215 | — |
| llama.cpp, 9B Q4_K_M, 19,417-token prompt, prompt processing | 2,907 t/s | 2,904 t/s | −0.1 % |
| … generation (700 tokens, 3 runs) | 64.6 t/s | 64.8 t/s | +0.3 % |
| … with MTP speculative decoding: prompt / generation | 2,617 / 117.1 t/s | 2,604 / 117.1 t/s | ≈ |
| `tools/vm/ga10x_cuda_smoke.py` | 7/7 | 7/7 | — |

All deltas are within run-to-run noise: **parity, no speedup** on this card (consistent with #1423).

`nvidia-smi -q` differences (timestamps, telemetry and identifiers removed): only `Addressing Mode: None` vs `HMM` (F-01). CUDA-visible VRAM `7820` vs `7840` MiB (F-02).

- **F-01 (known): no HMM.** Same as #436/#1136 and the RTX 3060 GA104 report.
- **F-02 (known): 20 MiB less CUDA-visible VRAM** (the 3060 GA104 report saw 9 MiB; #1136).

### Display: first GA104 output (Stage 2) `[O]`
Monitor: BenQ EX2780Q (27", 2560×1440, 40–144 Hz, DP 1.4 input) on the card's DisplayPort. Tools: `modetest`, `kmscube`, and a small probe (`gbmprobe.c`, about 200 lines of C, available on request) that allocates GBM buffers, renders with EGL/GLES, reads them back with `gbm_bo_map`, and scans them out with `drmModeSetCrtc` / `drmModePageFlip`.

| Test | Result |
|---|---|
| Hotplug | **PASS**: `hotplug/IRQ_HPD dpy_mask=0x200`; connector `DP-1` connected |
| EDID | **PASS**: 256 bytes, EDID 1.4, `BenQ EX2780Q`, 10 bpc, HDR static metadata block; 46 modes, preferred `2560x1440@144` |
| DP link training | **PASS**: `trained bw=0x0a lanes=4` at 1440p60, retrains to `bw=0x14 lanes=4` (HBR2) for 1440p144, `err=0x0` |
| DP audio | ELD programmed (`max_freq=3`); playback not tested |
| `modetest` dumb buffer, 2560x1440@59.95 | **PASS**: SMPTE bars correct, monitor OSD reports 2560×1440 60 Hz |
| `modetest -v` dumb buffers, 2560x1440@144 | **PASS**: flip rate 143.97–144.43 Hz (steady 144.00) over 25 s |
| CPU-filled GBM bo (`GBM_BO_USE_SCANOUT\|LINEAR`), SetCrtc | **PASS**: displayed correctly |
| GPU-rendered GBM surface, block-linear `0x300000000606014`, SetCrtc | **PASS**: displayed correctly |
| Page flips (1/s) between two CPU-filled linear bos | **PASS**: 30/30 flips, both images seen alternating |
| Page flips (1/s) between two GPU-rendered block-linear bos | **PASS**: 30/30 flips, both images seen alternating |
| `kmscube -m 0x300000000606014 -v 2560x1440-144` | **PASS**: cube spins smoothly, OSD reports 144 Hz, ~144 fps |
| GPU-rendered **LINEAR** GBM surface (`gbm_surface_create_with_modifiers(LINEAR)`, also `kmscube`'s default) | **FAIL (F-03)**: accepted, but black screen or loss of signal |

No kernel errors, Xids or flip failures were logged during any display test.

#### F-03: nvdriver accepts scanout of GPU-rendered LINEAR GBM surfaces that stock rejects with `-EINVAL`; result is a black screen or no signal
- **Allocation:** `gbm_surface_create_with_modifiers(gbm, 2560, 1440, GBM_FORMAT_XRGB8888, {DRM_FORMAT_MOD_LINEAR}, 1)`, render with GLES (`glClear` + scissored `glClear`), `eglSwapBuffers`, `gbm_surface_lock_front_buffer`. Stride 10240, modifier `0x0`.
- **The render lands:** `gbm_bo_map` readback on nvdriver returns the expected colours (`0x00ff00ff` corners, `0x0000ff00` centre; 2457/2457 sampled pixels non-zero).
- **Stock 580.196.07 (same VM, same monitor):** `drmModeAddFB2WithModifiers` succeeds, but **`drmModeSetCrtc` returns `-22`**; `kmscube` (default modifier LINEAR) exits with `failed to set mode: Invalid argument`.
- **nvdriver:** `drmModeAddFB2WithModifiers` and `drmModeSetCrtc` both return `0`, and `kmscube` page flips complete at 144 Hz (`Rendered 1727 frames in 11.99 s (144.0 fps)`, three linear fbs rotating in `debugfs/dri/0/state`), but the monitor shows **black (powered)** for kmscube and **loses signal** for the single SetCrtc. Nothing in dmesg.
- CPU-filled linear bos from `gbm_bo_create(..., GBM_BO_USE_SCANOUT | GBM_BO_USE_LINEAR)` with the same size, stride and format scan out fine on both drivers, so this is not LINEAR scanout in general.
- `[A]` The GPU-rendered linear surface is presumably placed in memory the display engine cannot scan out (stock's `-EINVAL` path), and nvdriver is missing the corresponding check in its SetCrtc/atomic/flip validation. Returning `-EINVAL` like stock would let compositors fall back to a block-linear modifier instead of showing black.
- **Repro:** `kmscube -D /dev/dri/card0` with no `-m`, or the probe's linear phase (`gbmprobe <connector> <crtc> <hold_s> 2`).

#### Minor observations
- **F-04:** nvdriver exposes 7 connectors (`HDMI-A-1`, `DP-1`…`DP-6`) and 46 modes for the monitor; stock exposes 4 (`HDMI-A-1`, `DP-1`…`DP-3`) and 35 modes. The card has 3 DP + 1 HDMI.
- **F-05:** loading `nvidia_rs_modeset` logs 48 `DPCD caps ... (read failed) ... fake` lines for the empty DP connectors.
- **F-06:** `nvidia_rs` keeps a module reference after the display modules unload, so `rmmod nvidia_rs` fails with `Module nvidia_rs is in use`. The display modules and bridges themselves unload cleanly (`teardown client free rc=0x0`). Seen on master and on #1964.
  - **Minimal repro, no userspace client:** after a VM boot, `modprobe nvidia_rs_drm` (GSP-RM boots), then `rmmod nvidia_rs_drm nvidia_rs_modeset`. `/sys/module/nvidia_rs/refcnt` stays `1` with no holders.
  - **Ruled out:** `modprobe nvidia_rs` then `rmmod nvidia_rs` alone is clean. Unmounting the installer's `/dev/nvidia-uvm` bind mount does not release the reference.
  - A VM reboot resets the card, and stock came up cleanly afterwards.

### PR #1964 (`efa023ac`): scanout fix and Wayland
Run on request from the PR thread, with **default parameters**: `AUTO_TUNE=0 AUTOLOAD=0 ./install.sh` and no `MODPROBE_ARGS`, giving `options nvidia_rs uvm_sysfs_compat=1 runtime_engines=1 pci_target=*`.
- **Build:** head `efa023acccf1c92f71c7d4291538ad2a57346431` (merge-base `65bc42c76`).
  - `make modules`: PASS. `check_kernel_module.py`: `"passed": true`, `largest_stack: 1016`.
  - `cargo test --workspace --lib`: 4676 passed, 0 failed.
  - `nvidia_rs.ko` srcversion `2A416A426FE49D3BA54D774`.
- **Bring-up:** `driver_version=auto` selected GSP-RM `580.196.07` on its own; `GSP-RM up` 0x48a ms after booter-load, result 0. BAR1 checks pass.

#### F-03 is fixed
| Case | master `b7d1ad33` | #1964 `efa023ac` | stock 580.196.07 |
|---|---|---|---|
| GPU-rendered LINEAR GBM surface, SetCrtc | `0`, loss of signal | **`-22`** | `-22` |
| `kmscube` default (LINEAR) | black screen | **`failed to set mode: Invalid argument`** | same |
| CPU-filled linear bo; GPU block-linear bo; `kmscube -m 0x300000000606014` at 144 Hz | displayed | displayed (144.0 fps) | displayed |

The PR logs the refusal:
```
nvidia_rs_modeset: kms_alloc_bind_ctxdma: ContextDma 0xa0001 over mem 0x90001: alloc status 0x33
nvidia_rs_modeset: kms_prepare_scanout: mem 0x90001: sysmem ContextDma alloc/bind failed; not scannable
```

#### Wayland session
The session was Sway 1.11 / wlroots 0.19.1 with the GLES2 renderer (`OpenGL ES 3.2 NVIDIA 580.196.07`), plus `foot` and `es2gears_wayland`.
- **Login:** greetd 0.10.3 autologin, which gives a logind session on `seat0` / `tty1`. The VM has no input devices, so nobody typed a password at a greeter.

| Item | Result |
|---|---|
| Login | **PASS**: desktop shown; primary plane `XR24`, modifier `0x300000000606014`; client at 144 fps |
| Resolution change `1440p144` → `1080p60` → back | **PASS**: DP retrained `bw=0x14` → `0x06` → `0x14`, `err=0x0`; client followed 144 → 60 → 144 fps |
| 8/10-bit format change | **PASS**: wlroots' first choice was refused (the primary plane offers `AB30`/`XB30`, not `XR30`/`AR30`), and it fell back to `XB30`. Back to `XR24` OK. No kernel modeset for either change. |
| VT switch tty1 → tty2 → tty1 | **Partial (F-08, same on master)**: the desktop returns, but the client may stop presenting frames |
| Logout + unload of the display modules | **PASS**, all `teardown ... rc=0x0`; `nvidia_rs` stays loaded (F-06) |
| Kernel log | 0 `flip without ContextDma`, 0 BAR1 mapping failures, no Xid, oops or WARN in every kernel log kept (5 boots) |

- **F-07: DP link training refused after a reboot from inside the guest.** Reproduced on master `b7d1ad33` and on #1964.
  - **Symptom:** every attempt is refused, and flips fail with `-5`; Sway's client is throttled to about 59 fps:
  ```
  kms_dp_ctrl_train: dpy 0x200: DP_CTRL bw=0x14 lanes=4 refused st=0xffff err=0x80000000; retrying with fallback
  nvidia_rs_drm: head 0 flip commit failed (-5)
  ```
  - **When:** 10 of 10 boots that followed a guest reboot (4 master, 6 #1964).
  - **When not:** the first boot after a fresh VM start (GPU coming from the host driver) trains fine, as in the checklist run above. So did an earlier master session where the monitor was plugged in during the boot.
  - **Stock,** after the same kind of reboot, trains fine and Sway runs at 144 fps.
  - **Ruled out:** refresh rate (at 60 Hz the refusal is at `bw=0xa`), time since boot (3 minutes), and replugging the cable after a failure. The sink caps line (`ext 0x14/0xc4 -> bw 0x14 lanes 4 live`) is the same in working and failing boots.
  - **After such a session** the display engine stays busy until reboot: `head 0: window not off before the detach`, flips `-16`, and on master also `pb make_room timeout`.
  - Both trees contain #1961 (DP link training on GSP-RM). The symptom matches the DP `flip commit failed (-5)` in #737.
- **F-08: VT switch.** Reproduced on master `b7d1ad33`.
  - **Switching away:** wlroots logs `Failed to disable CRTC` every time, on both builds and on stock; the kernel logs `head 0 disable commit failed (-16)`.
  - Sometimes an atomic commit also fails just before: `Invalid argument` in 2 of 5 #1964 runs, `Permission denied` in 2 of 4 master runs and on stock. In matched runs neither build logged one. `[A]` Probably a race with losing DRM master.
  - **After returning:** the desktop always comes back. `es2gears_wayland` then stops or crawls (about 1 fps) in most runs on both builds; matched master and #1964 runs were nearly identical.
  - **On stock,** the same client segfaults in `libwayland-client` at the return.

### Verification and hygiene
- Every number above comes from logs captured during the runs (kernel log, `nvidia-smi -q`, benchmark JSONL, `modetest`/`kmscube`/probe output, Sway log). What the monitor showed was confirmed by the person watching it; the Wayland resolution and format steps come from logs and debugfs.
- Before posting, the report and its excerpts were scanned for the hostname, user names, home and local paths, GPU UUID, board and monitor serials, MAC and LAN addresses. None remain.

### Not tested
Bare metal; Vulkan; HDMI output; VRR/HDR; DP audio playback; X11, GNOME and KDE sessions; a typed greeter login; the 620 GSP-RM path; suspend/resume.
