# Fork divergences from upstream nvdriver

This fork (`kwadratowyserek-hub/nvdriver`, branch `perf-0.4.0`) carries a small,
deliberate set of changes on top of upstream `nvdriver/nvdriver` master for an
RTX 3060 (GA106) Hyprland/Wayland desktop. Every divergence is listed here with
its reason and code site, so a future upstream pull knows exactly what to keep.

Rules:
- A divergence is kept only while upstream lacks the behavior or upstream's
  version would regress this machine. When upstream adopts it, drop the fork
  entry and mark it **Closed** with the upstream PR.
- The fork history is deliberately kept as ONE squashed commit on top of the
  upstream tip (`git merge-base` = upstream tip). Never re-add per-feature
  commits on top; amend or re-squash instead. This keeps pulls to a single
  3-way merge with a small, known conflict surface.
- IDs are `FD-<n>`, never reused.

---

## FD-1 — deep-S3 modeset teardown/rebuild + resume connector re-probe

- **Upstream**: has no deep-S3 modeset suspend/resume at all (`kms_pm_suspend_device`
  / `kms_pm_resume_device` do not exist upstream).
- **Fork**: tears the display session down at deep-S3 suspend and rebuilds it at
  resume (session re-init, IRQ re-registration, memory rebind), then re-probes
  connectors so the first post-resume commit is not silently refused. Without the
  re-probe the first commit returns 0 without reaching the GPU and every flip
  times out (`flip_done timed out`, black screen).
- **Why**: this machine uses deep S3; upstream never tested it.
- **Suspect it when**: black screen or `flip_done timed out` after a deep-S3 resume.
- **Code**: `kernel-open/nvidia-modeset/nvidia_rs_modeset.c`
  (`kms_pm_suspend_device`, `kms_pm_resume_device`, `kms_init_rm_display_session`,
  `nv_rs_ms_cb_suspend/resume`), `kernel-open/nvidia/pci_driver.c`
  (`nv_rs_modeset_notify_suspend/resume` wiring).
- **Status**: open. Upstream has not adopted deep-S3 modeset.

## FD-2 — kms_free_memory does not take pm_mem_lock on a NULL device

- **Upstream**: `kms_free_memory` has no `pm_mem_lock` at all.
- **Fork**: serializes memory teardown with `pm_mem_lock`, but only when `dev` is
  non-NULL. A disowned GEM/dma-buf release calls `free_memory(NULL, mem)`; locking
  `dev->pm_mem_lock` there dereferences NULL and deadlocks the caller (this shipped
  once as a boot-time black screen, Hyprland in D state).
- **Why**: the fork's `pm_mem_lock` (FD-1) must not run on the NULL-device path.
- **Suspect it when**: Hyprland stuck in `D` state at `kms_free_memory` on boot.
- **Code**: `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_free_memory`),
  regression-guarded by `tests/vm/test_modeset_0x40_nvos02_flags.py` case 9.
- **Status**: open.

## FD-3 — s2idle keeps the GPU in D0 for any live session — CLOSED (adopted upstream)

- **Upstream (was)**: `s2idle_keep_gpu` was an opt-in module param (default 0),
  mode 1 kept the GPU powered only on AC power with a UVM/CUDA VA-space (SD-170).
  A Wayland desktop has no UVM VA-space, so mode 1 did not cover it.
- **Upstream (now)**: commit `f9db91be` (PR #2747) added `s2idle_keep_gpu=2`,
  which keeps the GPU in D0 during suspend-to-idle for ANY initialised GPU with a
  live session, on any power source, with no UVM requirement — plus `cb6f9eef`
  (#2822) restores the programs' clock boosts for the sleep. This covers exactly
  what the fork's FD-3 did.
- **Fork action**: dropped the fork's `nv_rs_pm_stays_on` override in favour of
  upstream's `s2idle_keep_gpu=2`. `install.sh` now defaults
  `MODPROBE_ARGS` to include `s2idle_keep_gpu=2`, and `/etc/modprobe.d/nvdriver.conf`
  carries `options nvidia_rs ... s2idle_keep_gpu=2`. Mode 2 refuses S3 with
  `-EBUSY`, so the sleep target must stay s2idle (it is: `/sys/power/mem_sleep`).
- **Status**: **Closed** — adopted upstream (`f9db91be` #2747, `cb6f9eef` #2822).
  Kept here only as a record; the fork no longer diverges on s2idle keep-D0.

## FD-4 — 10-bit RGB formats + HDMI GCP color depth (CD) bits

- **Upstream**: advertises `ABGR2101010`/`XBGR2101010` and sends a basic HDMI AVI
  InfoFrame + GCP (clear AVMUTE) after each modeset (#2481), but its GCP carries
  no color-depth bits (CD byte 0 = "not indicated").
- **Fork**: additionally advertises `ARGB2101010`/`XRGB2101010`, maps them to
  `0xdf` in modeset and the Rust pushbuf, and sets the GCP CD bits from the
  head's actual format (`0x5` = 30-bit/10bpc, `0x4` = 24-bit/8bpc). Without the
  CD bits a 10-bit scanout is interpreted as 8-bit (posterized/dots).
- **Why**: the user runs 10-bit (`bitdepth = 10`, `XBGR2101010`) on HDMI.
- **Suspect it when**: weird colors/dots/posterization on a 10-bit mode.
- **Code**: `kernel-open/nvidia-drm/nvidia_rs_drm.c` (format list),
  `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`nvdisp_fourcc_is_10bpc`,
  `kms_set_hdmi_gcp_gsp`, `kms_send_hdmi_avi_gsp`),
  `src/nvidia/src/gpu/nvdisp_pushbuf.rs` (0xdf mapping).
- **Status**: open. Upstream lacks the CD bits and the ARGB/XRGB2101010 formats.

## FD-5 — PCI driver presents the name "nvidia" (fallback "nvidia_rs")

- **Upstream**: the PCI driver is named `nvidia_rs`.
- **Fork**: registers as `"nvidia"` so unpatched userspace (LACT, nvidia-smi,
  udev rules, NVIDIA management libs) recognises the driver, falling back to
  `"nvidia_rs"` when stock nvidia already owns the bus name. udev/install
  plumbing matches `nvidia*` and disambiguates via the module symlink.
- **Why**: userspace compatibility on this desktop.
- **Suspect it when**: LACT/nvidia-smi report "unsupported driver" or udev
  permissions are wrong for the DRM nodes.
- **Code**: `kernel-open/nvidia/pci_driver.c` (`.name = "nvidia"` + fallback),
  `kernel-open/nvidia/pci_adapter.c`, `packaging/arch/62-nvdriver-dev.rules`,
  `install.sh`, `uninstall.sh`.
- **Status**: open.

## FD-6 — le::idx::copy is generic over element type — CLOSED (dropped)

- **Upstream (was)**: `copy(dst: &mut [u8], src: &[u8])` byte-wise.
- **Fork (was)**: `copy<T: Copy>(dst: &mut [T], src: &[T])` so word arrays shared
  the no-`memcpy` loop.
- **Why dropped**: upstream `b2ceb3e9` (#2865) rewrote `copy`/`zero` to move 8
  bytes per step through `black_box` (still byte-only, no `memcpy`/`memset`).
  Every fork caller passes a `[u8; N]` byte array (verified across all 126 call
  sites), so the generic `<T>` was speculative and upstream's chunked byte copy
  serves every caller. The fork no longer diverges here.
- **Status**: **Closed** — dropped in favour of upstream `b2ceb3e9` (#2865).
