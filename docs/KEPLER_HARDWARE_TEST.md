# Kepler GK107M (mbp113) full hardware test

Target: `mbp113` (`root@10.10.5.74`), GK107M `10de:0fe9` (`0000:01:00.0`),
Debian `7.3.4+deb13-amd64`, 470.256.02 userspace, virtual KMS connector backed
by the panel's real EDID. The tests cover framebuffer/KMS scanout patterns,
OpenGL, Vulkan, rustmark, CUDA through hashcat, suspend/resume, color
correction and resolution switching.

## 1. Build and deploy the modules

Build and validate offline first (`tools/validate_all.sh` and `make modules`).
The rebased tree splits DMA retention into `nvidia_rs_dma_retention.ko`, so
install all dependencies, not just the three historical modules:

```sh
TS=$(date +%Y%m%d-%H%M%S)
# Backup the currently installed modules on mbp113.
ssh -i tmp/ssh/mbp113_key root@10.10.5.74 \
  "mkdir -p /root/nvdriver-backup-$TS && \
   cp -a /lib/modules/7.3.4+deb13-amd64/updates/nvdriver/*.ko /root/nvdriver-backup-$TS/"

scp -i tmp/ssh/mbp113_key \
  kernel-open/nvidia_rs.ko kernel-open/nvidia_rs_dma_retention.ko \
  kernel-open/nvidia_rs_modeset.ko kernel-open/nvidia_rs_drm.ko \
  kernel-open/nvidia_rs_peermem.ko \
  root@10.10.5.74:/lib/modules/7.3.4+deb13-amd64/updates/nvdriver/

ssh -i tmp/ssh/mbp113_key root@10.10.5.74 \
  'depmod -a 7.3.4+deb13-amd64 && modprobe --show-depends nvidia_rs && sync && \
   systemd-run --collect --on-active=2 --unit=kepler-deploy-reboot /sbin/reboot -f'
```

The host is configured in `/etc/modprobe.d/nvdriver.conf` and
`/etc/modules-load.d/nvdriver.conf` to auto-load `nvidia_rs`,
`nvidia_rs_modeset` and `nvidia_rs_drm` with:

```text
options nvidia_rs pci_target=0000:01:00.0 runtime_engines=0 hardware_inventory=1 \
  driver_version=470.256.02 open_trace=1 nv_rs_pci_core_pm=1 \
  compat_chardev_major=1 uvm_sysfs_compat=1
options nvidia_rs_modeset virtual_display=1 virtual_edid_hex=<panel EDID> \
  kep_native_timing=1 kep_zoom=1 kep_crc_probe=1 kep_sor_restore=1 \
  kep_dump_ranges=0 kep_go=0 kep_dpcd_probe=1 kep_panel_power=1 \
  kep_edp_wake=1 kep_dp_train=0 kep_dp_scripts=1 kep_cursor_log=1 \
  kep_restore_state=1 kep_resume_vbios_post=24
options nvidia_rs_drm modeset=1 fbdev=1
```

After the reboot, take the pre-test health gate before opening any GPU node:

```sh
ssh -i tmp/ssh/mbp113_key root@10.10.5.74 '
  cat /proc/sys/kernel/tainted
  ps -eLo stat,comm | grep -E "^D.*(nv_open_q|nvidia_rs|nouveau)" || echo no-D-state
  readlink -f /sys/bus/pci/devices/0000:01:00.0/driver   # nvidia_rs
  cat /proc/sys/kernel/random/boot_id
  cat /sys/class/drm/card1-eDP-1/status /sys/class/drm/card1-eDP-1/enabled
  cat /sys/class/drm/card1-eDP-1/modes
  cat /sys/class/graphics/fb0/virtual_size /sys/class/graphics/fb0/stride
  dmesg | grep -E "Kepler B1 ready|SOR[0-9] selected|registered DRM device"'
```

Expected: driver `nvidia_rs`, `card1-eDP-1 connected/enabled`, modes
`2880x1800 1440x900`, `Kepler B1 SOR2 selected`, `Kepler B1 ready` and
`nvidia_rs_drm: registered DRM device`. `tainted=12801` is the known baseline
(OOT/unsigned plus an earlier WARN); no oops bit (`128`) or D-state GPU task is
acceptable.

## 2. Helper files

Copy the helpers to `/root/kepler-hw` (the script mirrors them to
`/tmp/kepler-hw` so the unprivileged session user can read them), and compile
the direct DRM gamma helper:

```sh
ssh -i tmp/ssh/mbp113_key root@10.10.5.74 'mkdir -p /root/kepler-hw'
scp -i tmp/ssh/mbp113_key \
  gists/kepler_capture.py gists/kepler_displayconfig_test.py \
  gists/kepler_fb_commit.py gists/fb_tiled_paint.py \
  tools/kepler_gamma_lut.c tools/kepler_resolution_test.py \
  tools/kepler_hw_suite.sh \
  root@10.10.5.74:/root/kepler-hw/
ssh -i tmp/ssh/mbp113_key root@10.10.5.74 \
  'cd /root/kepler-hw && \
   gcc -O2 -Wall -Wextra $(pkg-config --cflags libdrm) -o gamma_set \
       kepler_gamma_lut.c $(pkg-config --libs libdrm) -lm && \
   chmod +x *.py gamma_set kepler_hw_suite.sh'
```

## 3. One-shot full suite

```sh
OUT=/tmp/kepler-hw-out/full-$(date +%Y%m%d-%H%M%S)
ssh -i tmp/ssh/mbp113_key root@10.10.5.74 \
  "OUT=$OUT HELPER_DIR=/root/kepler-hw \
   systemd-run --unit=kepler-hw-suite --collect --property=Type=exec \
   /bin/sh -c 'OUT=$OUT HELPER_DIR=/root/kepler-hw \
   sh /root/kepler-hw/kepler_hw_suite.sh > /root/kepler-hw-out/suite-stdout.log 2>&1'"
```

Poll `/tmp/kepler-hw-out/full-.../suite.log` until `SUITE_DONE fail=0`, then copy
`$OUT` to the workspace evidence tree. The suite runs the tests below in one
boot, keeps the original boot ID, records `RESULT PASS|FAIL <name> <detail>`
lines and leaves GNOME running again at the end.

## 4. Individual test commands

All user commands below use the active GNOME Wayland session:

```sh
U=1000; UNAME=axet; RT=/run/user/$U
WNAME=$(ls -1 "$RT"/wayland-? 2>/dev/null | head -1 | xargs -r basename)
DISP=:0
XAUTH=$(ls -1 "$RT"/.mutter-Xwaylandauth.* | head -1)
user_env="env XDG_RUNTIME_DIR=$RT DBUS_SESSION_BUS_ADDRESS=unix:path=$RT/bus \
  WAYLAND_DISPLAY=$WNAME DISPLAY=$DISP XAUTHORITY=$XAUTH \
  XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_DESKTOP=gnome"
x11_env="env -u WAYLAND_DISPLAY XDG_RUNTIME_DIR=$RT \
  DBUS_SESSION_BUS_ADDRESS=unix:path=$RT/bus DISPLAY=$DISP XAUTHORITY=$XAUTH"
```

### GNOME, resolution and color management

* Check the panel is the internal connector:
  `runuser -u $UNAME -- $user_env python3 -u /tmp/kepler-hw/kepler_displayconfig_test.py`
  must print `MONITOR conn=eDP-1 ... 'is-builtin': True`,
  `MODE1440_VERIFY_OK`, `GAMMA_SET_OK`, `GAMMA_GET_AFTER ... changed_R=True`,
  `GAMMA_RESTORE_READBACK ... identical=True` and
  `NIGHTLIGHT_GAMMA active ... changed_from_before=True`.
* Exercise an actual mode change between the two advertised modes and restore:
  `runuser -u $UNAME -- $user_env python3 -u /tmp/kepler-hw/kepler_resolution_test.py /tmp/kepler-res`
  must print `MODE_APPLIED=... MATCH=True` and `MODE_RESTORED=... MATCH=True`.
  This uses Mutter `DisplayConfig.ApplyMonitorsConfig` method 1 (temporary).

### OpenGL

The machine is hybrid (Intel i915 + NVIDIA GK107M), so force the NVIDIA GPU for
GLX/Xwayland:

```sh
runuser -u axet -- $x11_env DRI_PRIME=pci-0000_01_00_0 \
  __NV_PRIME_RENDER_OFFLOAD=1 __GLX_VENDOR_LIBRARY_NAME=nvidia \
  glxinfo -B
runuser -u axet -- $x11_env DRI_PRIME=pci-0000_01_00_0 \
  __NV_PRIME_RENDER_OFFLOAD=1 __GLX_VENDOR_LIBRARY_NAME=nvidia \
  timeout 5 glxgears -info
```

Expected: `OpenGL renderer string: NVIDIA GeForce GT 750M/PCIe/SSE2`,
`GL_VERSION = 4.6.0 NVIDIA 470.256.02`, animated gears and a ScreenCast/camera
capture of the window.

### Vulkan

```sh
runuser -u axet -- $user_env vulkaninfo --summary
runuser -u axet -- $x11_env timeout 8 vkcube --gpu_number 1 --wsi xcb --c 10
```

Expected: `vulkaninfo` lists `NVIDIA GeForce GT 750M`, `driverInfo = 470.256.02`,
API `1.2.175`; `vkcube` prints `Selected GPU 1: NVIDIA GeForce GT 750M` and exits
0 after 10 frames. On this build, use Xwayland (`--wsi xcb`) for Vulkan/GL
client windows: mutter reports zero-copy disabled for `/dev/dri/card1`, and a
native-Wayland client swapchain can fail dmabuf import (`error 7: failed to
import supplied dmabufs`).

### Rustmark (OpenGL and Vulkan)

```sh
runuser -u axet -- $user_env rustmark --list-gpus
runuser -u axet -- $user_env rustmark --check
for be in vulkan gl; do
  runuser -u axet -- $x11_env timeout 25 rustmark --gpu 0 --backend $be \
    --preset quick --resolution 640x360 --window-size 1280x720 \
    --duration 12 --warmup 2 --json /tmp/rustmark-$be.json
done
```

Expected: `rustmark --list-gpus` shows `[0] NVIDIA GeForce GT 750M` at
`0000:01:00.0` (`driver 471.0.2.0`, VRAM 2.0 GiB), `--check` validates the
SPIR-V shaders, and both backends write a JSON report with frames > 0 and FPS >
0 (`OpenGL 3.3.0 NVIDIA 470.256.02` / `Vulkan 1.2.175`). Capture ScreenCast and
webcam frames while the window is animating.

### CUDA through hashcat

Run from `/tmp` (the unprivileged user cannot read `/root` as its working
directory):

```sh
(cd /tmp && runuser -u axet -- $user_env hashcat -I)
(cd /tmp && runuser -u axet -- $user_env timeout 150 \
  hashcat --self-test-disable -b -m 0 --backend-devices 1)
```

Expected: CUDA 11.4, `NVIDIA GeForce GT 750M`, clock 925 MHz, 1999 MB total;
the MD5 benchmark exits 0 and reports `Speed.#1` (self-test is disabled because
the synthetic Kepler engine executes the built-in copy kernels, not arbitrary
compute kernels). `/root/cudatest` also checks
`cuInit`/`cuCtxCreate`/`cuCtxDestroy`.

### Framebuffer + KMS pattern tests

Stop the compositor and fbcon, force an fbdev commit, and paint linear patterns
using the panel's 32 bpp XRGB framebuffer:

```sh
timeout 20 systemctl stop greetd.service
timeout 10 loginctl terminate-user axet
timeout 10 pkill -TERM -u 1000; sleep 2; timeout 10 pkill -KILL -u 1000
timeout 5 chvt 1
for v in /sys/class/vtconsole/vtcon*; do
  grep -q 'frame buffer' "$v/name" 2>/dev/null && [ "$(cat "$v/bind")" = 1 ] && echo 0 > "$v/bind"
done
echo 0 > /sys/class/graphics/fb0/blank
python3 /tmp/kepler-hw/kepler_fb_commit.py
python3 /tmp/kepler-hw/fb_tiled_paint.py /dev/fb0 --layout linear --pattern bars
```

Camera capture (the built-in webcam looks at the panel):

```sh
CAM=$(for d in /sys/class/video4linux/video*; do \
  [ "$(cat "$d/index" 2>/dev/null)" = 0 ] && echo /dev/${d##*/} && break; done)
v4l2-ctl -d "$CAM" -c auto_exposure=1 -c exposure_time_absolute=300 -c gain=2 \
  -c white_balance_automatic=1 -c brightness=0 -c saturation=128 \
  -c contrast=34 -c gamma=105 -c sharpness=0
ffmpeg -hide_banner -loglevel error -f v4l2 -input_format yuyv422 \
  -video_size 1920x1080 -framerate 5 -i "$CAM" -frames:v 1 -q:v 2 \
  -y /tmp/cam-bars.jpg
```

The suite sweeps the full 23 phases (`white black bars bw rainbow grayscale
gradient ch32 ch16 xs04 xs08 xs16 ys04 ys08 ys16 ys32 ys64 ruler bottom
bottomrows gobrows padmagenta barsfin`), storing two PPM frames per phase.
Analyze the fetched frames and runner log with
`tools/kepler_pattern_analyze.py <pattern-runner.out> <frames-dir> --prefix camfull`.

### Direct color correction (DRM gamma LUT)

With fbdev active and grayscale painted, program a 2.2 gamma ramp and restore
1.0. First install a neutral legacy ramp because the compositor may have left
its 1024-entry calibration LUT active in the head:

```sh
/root/kepler-hw/gamma_set /dev/dri/card1 1.0   # neutral 256-entry baseline
python3 /tmp/kepler-hw/fb_tiled_paint.py /dev/fb0 --layout linear --pattern grayscale
/root/kepler-hw/gamma_set /dev/dri/card1 2.2   # rmid 14386, visibly darker
/root/kepler-hw/gamma_set /dev/dri/card1 1.0   # rmid 32896, ramp restored
```

Take webcam JPEGs before/during/after and check
`dmesg | grep 'Kepler B1 gamma LUT programmed'`: the driver logs the prepared
256-entry LUT commit. The GNOME/DisplayConfig test above separately verifies
the 1024-entry mutter GAMMA_LUT and Night Light color correction.

### Suspend/resume (real S3)

Keep a visible pattern on fbdev (or the GNOME desktop) and arm an RTC wake plus
a CF9 fallback. Unmount efivarfs in every process namespace first, or suspend
blocks:

```sh
python3 /tmp/kepler-hw/fb_tiled_paint.py /dev/fb0 --layout linear --pattern bars
BOOT=$(cat /proc/sys/kernel/random/boot_id)
sync
for pid in /proc/[0-9]*; do p=${pid#/proc/};
  [ "$(cat /proc/$p/comm 2>/dev/null)" = kdevtmpfs ] && continue
  ns=$(readlink /proc/$p/ns/mnt 2>/dev/null) || continue
  case " $SEEN " in *" $ns "*) continue;; esac; SEEN="$SEEN $ns"
  timeout 2 nsenter -t "$p" -m umount /sys/firmware/efi/efivars 2>/dev/null || true
done
timeout 2 umount /sys/firmware/efi/efivars 2>/dev/null || true
echo none > /sys/power/pm_test; echo 0 > /sys/power/pm_async
echo 0 > /sys/class/rtc/rtc0/wakealarm; echo +20 > /sys/class/rtc/rtc0/wakealarm
echo mem > /sys/power/state   # returns after the RTC alarm wakes the board
cat /proc/sys/kernel/random/boot_id   # must equal $BOOT
dmesg | grep -E 'PM: suspend (entry|exit)|Kepler B1 restored after resume'
```

Expected: `PM: suspend entry (deep)`, `Kepler B1 restored after resume`,
`PM: suspend exit`; same boot ID and unchanged taint/health; a webcam capture
after resume shows the same pattern. Restart the desktop with:

```sh
rm -f /run/greetd.run; systemctl reset-failed greetd; systemctl start greetd
```

then re-run the resolution test and a short rustmark Vulkan run to confirm the
desktop and GPU work after resume.

## 5. Last full run (2026-12-30)

Target boot `59cbd5f7-e2e8-4b8c-96e9-c14620207d06`, kernel
`7.3.4+deb13-amd64`, modules:

- `nvidia_rs.ko` `4791fe35278bb7a4b309a7cf99464c2e`
- `nvidia_rs_dma_retention.ko` `bbbc55ff179dd14982c956ff43b89ab6`
- `nvidia_rs_modeset.ko` `4dbe26f0d22cc29be54c5b59ca245597`
- `nvidia_rs_drm.ko` `d8bf9345f761ee287a847846761f6bae`

All checks passed on that boot without a reboot (`SUITE_DONE fail=0` in the
suite log; `tainted=12801`, no D-state GPU task before/after each phase):

- GNOME Wayland session on `eDP-1`, `is-builtin: True`; resolution switched
  1440x900 <-> 2880x1800 and restored; mutter GAMMA_LUT and Night Light gamma
  changed and restored.
- OpenGL: `NVIDIA GeForce GT 750M/PCIe/SSE2`, `4.6.0 NVIDIA 470.256.02`;
  Vulkan: `NVIDIA GeForce GT 750M`, driver `470.256.02`; `vkcube --wsi xcb`
  exits 0.
- Rustmark: Vulkan 57 frames / OpenGL 183 frames (12 s quick runs), both JSON
  reports valid, visible window captured.
- CUDA: `cuInit`/context smoke OK; `hashcat -I` reports CUDA 11.4, 925 MHz,
  1999 MB; `hashcat --self-test-disable -b -m 0 --backend-devices 1` exits 0 at
  10644.6 MH/s.
- KMS/fbdev: 23-phase pattern sweep produced 46 camera frames; bars/bw score 8/8
  `WYCGMRBK` / `WKWKWKWK`, stripes/checkers/ramp/ruler/bottom patterns match
  the run-113/114 analysis. Direct DRM 256-entry gamma LUT changed
  `rmid=32896 -> 14386 -> 32896`, with dark/restored camera captures matching
  the ramp.
- Real S3: same boot ID, uptime advanced +26 s, taint unchanged,
  `Kepler B1 restored after resume` and `PM: suspend exit` in dmesg; camera
  before/after frames match; GNOME restarted, eDP/resolution and rustmark
  Vulkan still passed post-resume.

Artifacts for that run are in
`evidence/kepler-470/full-hardware-test-20261230/` (and `gamma-clean/` for the
neutral-baseline gamma captures). Raw 46 camera PPM frames are stored under
`frames/` and summarized in `pattern-analysis.txt`.
