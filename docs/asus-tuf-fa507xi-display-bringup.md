# ASUS TUF A15 FA507XI dGPU-Only / MUX Display Bring-Up Checklist

Offline preparation checklist for dGPU-only / MUX display testing on the ASUS TUF A15 FA507XI.
Do **not** invent hardware values; fill `TBD` entries only from an attended stock baseline.

## Fixed Identifiers

- **System:** ASUS TUF A15 FA507XI
- **dGPU:** AD106M (`NVIDIA GeForce RTX 4070 Laptop GPU`), PCI `10de:2860` at `0000:01:00.0`
- **Subsystem:** `1043:23bd`
- **VBIOS:** `95.06.1E.00.89`
- **Hybrid-mode panel owner (issue #716):** AMD Phoenix iGPU drives the internal panel in hybrid mode

## Safety & Preconditions

- **AC power must be online** before any GPU or display test.
- Follow [AGENTS.md section 2](../AGENTS.md#2-machine-safety-rules-geodd03):
  - Check `/proc/sys/kernel/tainted` (no oops/WARN) and `ps -eo stat,comm` (no `D`-state `nv_open_q`/`nvidia`) before opening `/dev/nvidia*`.
  - Wrap every command touching `/dev/nvidia*` in a short foreground `timeout`.
  - Never reset/remove a GPU via sysfs or `setpci`, never run unconfirmed `mmiotrace`, and never run `reboot`/`shutdown`/`poweroff` from an agent.
- Use `tools/verify_desktop_acceptance.sh` (auto-discovers `0x10de` DRM card/render node) and `tools/ioctl_capture/desktop_gl_vk_probe.c` (`--expect-renderer`, separate `gles_result=` and `vk_result=` lines) to confirm NVIDIA rendering rather than AMD/llvmpipe fallback.

## Display Ownership State Matrix

| State | Meaning | Required Evidence |
|---|---|---|
| `AMD-driven hybrid` | AMD Phoenix iGPU owns the internal panel; NVIDIA dGPU acts as offload/render node only. | Internal panel connector (`eDP-*`) is `connected` under `/sys/class/drm/cardN-*/status` where that DRM card's `/sys/class/drm/cardN/device/vendor` is `0x1002` (`amdgpu`); NVIDIA (`0x10de`) DRM card shows no connected internal panel; `desktop_gl_vk_probe` on the `0x10de` render node still reports `NVIDIA` in `gles_result` / `vk_result`. |
| `NVIDIA-driven internal panel` | MUX / dGPU-only mode routes the internal panel directly to `0000:01:00.0`. | Internal panel connector (`eDP-*` or `DP-*`) is `connected` under the `0x10de` DRM card (`device/driver` is `nvidia` or `nvidia_rs`) with valid modes; `vulkaninfo --summary` and `desktop_gl_vk_probe --expect-renderer` confirm NVIDIA; active compositor (`gnome-shell` / Wayland) scans out via `0x10de`. |
| `unknown` | Ownership cannot be proved (ambiguous sysfs, missing DRM card, software renderer, or unverified MUX state). | Missing/unmatched `0x10de` DRM card, disconnected or absent panel connectors on both GPUs, `llvmpipe`/non-NVIDIA renderer, or incomplete sysfs/log capture. Treat as **not ready** for display bring-up until classified. |

## Stock Baseline Fields to Record

| Field | Value |
|---|---|
| Panel EDID identity | TBD (needs attended session) |
| Native timing/refresh | TBD (needs attended session) |
| Expected connector owner | TBD (needs attended session) |
| Brightness mechanism | TBD (needs attended session) |
| Recovery route back to hybrid | TBD (needs attended session) |

## Out of Scope for Remote Work (Physical Presence Required)

The following operations require hands-on physical access and are **out of scope** for unattended remote sessions:

- First MUX / dGPU-only boot (BIOS/UEFI or MUX switch reboot)
- Lid close / lid open transitions
- Charger removal / AC-to-battery transitions
- Physical external display hotplug (HDMI / USB-C DP)
- Suspend / resume (`S3` / `s2idle`)

## Smoke Tooling Coverage & Known Gaps (`tools/desktop_drm_smoke.c`, `tools/vm/run_desktop_drm_guest.py`)

- **Already covered (19 checks):** DRM open/version/caps, resources/first usable connected connector/first mode query, dumb FB + `ADDFB2`/`RMFB`, `GET_DEV_INFO`, `DMABUF`/`FENCE_SUPPORTED`, NVKMS GEM/PRIME/SEMSURF/USERMEM/CRC32/unique-id/permissions, `DRM_MODE_ATOMIC_TEST_ONLY`, atomic modeset + `DRM_MODE_PAGE_FLIP_EVENT` completion, NVKMS ioctl sequence, and guest clean `rmmod`.
- **Selection added:** `--card <path>` and `--connector <name>` on `desktop_drm_smoke.c` (default `/dev/dri/card0` and the first usable connected connector, skipping disconnected connectors and those without modes or a usable CRTC).
- **Remaining gaps:**
  - `check_atomic_modeset_vblank` marks success before attempting atomic CRTC disable and FB/GEM teardown and ignores those teardown ioctl results (teardown is attempted, not verified).
  - Output JSON does **not** label `virtual_display=1` vs real hardware (`run_desktop_drm_guest.py` runs with `virtual_display=1`).
  - `check_modeset_ioctl` hardcodes virtual DP assumptions (`ctype=0`, `sigfmt=3`, `1920x1080` at index 0) that are not valid for arbitrary real panels.
  - DRM path does not enumerate all connectors by default or parse raw EDID blob properties.
