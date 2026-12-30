#!/bin/sh
# Full Kepler GK107M (mbp113) hardware regression suite.
#
# Runs on the target as root with nvidia_rs + nvidia_rs_modeset + nvidia_rs_drm
# already loaded and a GNOME Wayland session active.  Exercises:
#   - GNOME/eDP-1 built-in connector, resolution switch/restore, GLX, Vulkan,
#     rustmark OpenGL/Vulkan, CUDA via hashcat and color correction (gamma +
#     Night Light);
#   - toggling to fbdev: KMS/fbdev commit, full 23-phase camera pattern sweep,
#     direct DRM gamma LUT set/restore;
#   - real S3 suspend/resume with same boot_id, B1 restore and visible pattern;
#   - GNOME restart and post-resume Vulkan/rustmark verification.
#
# Helper files expected in $HELPER_DIR (world-readable copy is made at
# /tmp/kepler-hw): fb_tiled_paint.py, kepler_fb_commit.py, kepler_capture.py,
# kepler_displayconfig_test.py, kepler_resolution_test.py, gamma_set.
set -u

BDF=${BDF:-0000:01:00.0}
USER_NAME=${USER_NAME:-axet}
U=$(id -u "$USER_NAME")
HELPER_DIR=${HELPER_DIR:-/root/kepler-hw}
OUT=${OUT:-/tmp/kepler-hw-out/full-$(date +%Y%m%d-%H%M%S)}
BL=/sys/class/backlight/gmux_backlight/brightness
BLORIG=$(cat "$BL" 2>/dev/null || echo 241)
case "$BLORIG" in 0|"") BLORIG=241 ;; esac
BLTARGET=${BLTARGET:-512}
FRAMES=$OUT/frames
PROUT=$OUT/pattern-runner.out
FAIL=0
DEADMAN=""

mkdir -p "$OUT" "$FRAMES"
chmod 0777 "$OUT" "$FRAMES"
: > "$OUT/suite.log"
pretty() { printf '%s\n' "$*" | tee -a "$OUT/suite.log"; }
result() { # result <PASS|FAIL> <name> <detail>
	if [ "$1" = PASS ]; then pretty "RESULT PASS $2 $3"; else FAIL=$((FAIL+1)); pretty "RESULT FAIL $2 $3"; fi
}
record_health() {
	pretty "HEALTH $1 boot=$(cat /proc/sys/kernel/random/boot_id) taint=$(cat /proc/sys/kernel/tainted) uptime=$(cut -d' ' -f1 /proc/uptime) driver=$(readlink -f /sys/bus/pci/devices/$BDF/driver 2>/dev/null)"
	D=$(ps -eLo stat,comm 2>/dev/null | grep -E '^D.*(nv_open_q|nvidia_rs|nouveau)' || true)
	[ -z "$D" ] && pretty "DSTATE $1 none" || pretty "DSTATE $1 $D"
}
bl_set() { [ -w "$BL" ] && { echo "$1" > "$BL" 2>/dev/null || true; }; }

rm -rf /tmp/kepler-hw
cp -a "$HELPER_DIR" /tmp/kepler-hw
chmod -R a+rX /tmp/kepler-hw
chmod +x /tmp/kepler-hw/*.py /tmp/kepler-hw/gamma_set 2>/dev/null || true
cp /tmp/kepler-hw/kepler_capture.py /tmp/kepler_capture.py
chmod 0644 /tmp/kepler_capture.py

# Find the panel's DRM card from PCI, never assume card0 (i915 is card0 here).
NV_CARD=
for c in /sys/bus/pci/devices/$BDF/drm/card*; do
	[ -e "$c" ] && NV_CARD=$(basename "$c")
done
[ -n "$NV_CARD" ] || { pretty "FATAL no DRM card for $BDF"; exit 1; }
DRM_NODE=/dev/dri/$NV_CARD

camdev() {
	for d in /sys/class/video4linux/video*; do
		[ "$(cat "$d/index" 2>/dev/null)" = 0 ] || continue
		echo "/dev/${d##*/}"
		return 0
	done
	echo /dev/video0
}
cam_setup() {
	c=$(camdev)
	v4l2-ctl -d "$c" -c auto_exposure=1 -c exposure_time_absolute=300 \
		-c gain=2 -c white_balance_automatic=1 -c brightness=0 \
		-c saturation=128 -c contrast=34 -c gamma=105 -c sharpness=0 >/dev/null 2>&1 || true
}
shotppm() {
	c=$(camdev)
	cam_setup
	timeout 40 ffmpeg -hide_banner -loglevel error -f v4l2 \
		-input_format yuyv422 -video_size 1920x1080 -framerate 5 \
		-i "$c" -frames:v 1 -pix_fmt rgb24 -y "$1" </dev/null >/dev/null 2>&1
}
shotjpg() {
	c=$(camdev)
	cam_setup
	timeout 40 ffmpeg -hide_banner -loglevel error -f v4l2 \
		-input_format yuyv422 -video_size 1920x1080 -framerate 5 \
		-i "$c" -frames:v 1 -q:v 2 -y "$1" </dev/null >/dev/null 2>&1
}

session_env_ok() {
	[ -S "/run/user/$U/bus" ] || return 1
	for w in "/run/user/$U"/wayland-*; do
		[ -S "$w" ] && case "$w" in *.lock) ;; *) return 0 ;; esac
	done
	return 1
}
refresh_session_env() {
	RT=/run/user/$U
	WNAME=$(ls -1 "$RT"/wayland-* 2>/dev/null | grep -v '\.lock$' | head -1 | sed 's#.*/##')
	[ -n "$WNAME" ] || WNAME=wayland-0
	XAUTH=$(ls -1 "$RT"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
	DISP=$(runuser -u "$USER_NAME" -- env XDG_RUNTIME_DIR="$RT" \
		DBUS_SESSION_BUS_ADDRESS="unix:path=$RT/bus" \
		systemctl --user show-environment 2>/dev/null |
		sed -n 's/^DISPLAY=//p' | head -1)
	if [ -z "$DISP" ]; then
		DISP=$(ls -1 /tmp/.X11-unix 2>/dev/null | sed -n 's/^X\([0-9][0-9]*\)$/:\1/p' | head -1)
	fi
	[ -n "$DISP" ] || DISP=:0
}
user_cmd() {
	refresh_session_env
	runuser -u "$USER_NAME" -- env XDG_RUNTIME_DIR="$RT" \
		DBUS_SESSION_BUS_ADDRESS="unix:path=$RT/bus" \
		WAYLAND_DISPLAY="$WNAME" DISPLAY="$DISP" XAUTHORITY="$XAUTH" \
		XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=GNOME \
		XDG_SESSION_DESKTOP=gnome "$@"
}
user_x11() {
	refresh_session_env
	runuser -u "$USER_NAME" -- env -u WAYLAND_DISPLAY XDG_RUNTIME_DIR="$RT" \
		DBUS_SESSION_BUS_ADDRESS="unix:path=$RT/bus" \
		DISPLAY="$DISP" XAUTHORITY="$XAUTH" XDG_SESSION_TYPE=x11 "$@"
}
stop_gnome() {
	pretty "--- stopping greetd/GNOME $(date -Is) ---"
	timeout 20 systemctl stop greetd.service 2>/dev/null || true
	timeout 10 loginctl terminate-user "$USER_NAME" 2>/dev/null || true
	timeout 10 pkill -TERM -u "$U" 2>/dev/null || true
	i=0
	while [ $i -lt 15 ]; do
		ps -eo pid,user,stat,comm 2>/dev/null |
			awk -v u="$USER_NAME" '$2 == u && $3 !~ /^Z/ {found=1} END{exit !found}' ||
			break
		sleep 1
		i=$((i+1))
	done
	timeout 10 pkill -KILL -u "$U" 2>/dev/null || true
	i=0
	while [ $i -lt 15 ]; do
		ps -eo pid,stat,comm 2>/dev/null |
			grep -qE 'gnome-shell|Xwayland|mutter|gnome-session|gsd-|gnome-remote|gst-plugin' || break
		sleep 1
		i=$((i+1))
	done
	timeout 5 chvt 1 2>/dev/null || true
	pretty "gnome stopped after ${i}s holders=$(fuser "$DRM_NODE" 2>&1 | tr '\n' ' ')"
}
start_gnome() {
	pretty "--- starting greetd/GNOME $(date -Is) ---"
	refresh_session_env
	pgrep -u "$U" -x gnome-shell >/dev/null 2>&1 || {
		rm -f /run/greetd.run /run/user/$U/wayland-* /tmp/.X11-unix/X* /tmp/.X*-lock 2>/dev/null || true
	}
	systemctl reset-failed greetd.service 2>/dev/null || true
	timeout 20 systemctl start greetd.service
	i=0
	while [ $i -lt 60 ]; do
		refresh_session_env
		[ -S "$RT/bus" ] && [ -S "$RT/$WNAME" ] && pgrep -u "$U" -x gnome-shell >/dev/null 2>&1 && break
		sleep 1
		i=$((i+1))
	done
	pretty "greetd start rc=$? wait=${i}s wayland=${WNAME:-none} display=${DISP:-none}"
	sleep 6
}
capture_screen() { # capture_screen <name>
	user_cmd timeout 25 python3 /tmp/kepler-hw/kepler_capture.py "$OUT/$1.png" "" 1 0 >>"$OUT/suite.log" 2>&1 || true
	shotjpg "$OUT/$1.jpg" || true
}

record_health start
pretty "OUT=$OUT card=$NV_CARD node=$DRM_NODE helper=$HELPER_DIR"
pretty "MD5 $(md5sum /lib/modules/$(uname -r)/updates/nvdriver/nvidia_rs*.ko 2>/dev/null | tr '\n' ' ')"
pretty "CMDLINE $(cat /proc/cmdline)"
pretty "MODES $(tr '\n' ' ' < /sys/class/drm/$NV_CARD-eDP-1/modes 2>/dev/null)"
pretty "FB $(cat /sys/class/graphics/fb0/name 2>/dev/null) $(cat /sys/class/graphics/fb0/virtual_size 2>/dev/null) stride=$(cat /sys/class/graphics/fb0/stride 2>/dev/null) bpp=$(cat /sys/class/graphics/fb0/bits_per_pixel 2>/dev/null)"
pretty "BACKLIGHT orig=$BLORIG target=$BLTARGET"

# Safety net: reboot if the suite wedges the machine (pre-authorized test host).
DEADMAN="kepler-hw-deadman-$$"
systemd-run --unit="$DEADMAN" --collect --property=Type=exec \
	/bin/sh -c 'sleep 1500; /sbin/reboot -f' >/dev/null 2>&1 || true
bl_set "$BLTARGET"

# ---- GNOME Wayland session tests -----------------------------------------
if ! session_env_ok; then
	start_gnome
fi
if session_env_ok && pgrep -u "$U" -x gnome-shell >/dev/null 2>&1; then
	result PASS gnome-session "wayland=$(ls -1 /run/user/$U/wayland-? 2>/dev/null | head -1) shell=$(pgrep -u $U -x gnome-shell | head -1)"
else
	result FAIL gnome-session "no wayland session"
fi
capture_screen gnome-desktop

# Connector identity + DisplayConfig resolution/gamma/Night Light.
refresh_session_env
user_cmd timeout 120 python3 -u /tmp/kepler-hw/kepler_displayconfig_test.py > "$OUT/displayconfig.log" 2>&1
rc=$?
if [ $rc -eq 0 ] && grep -q "conn=eDP-1" "$OUT/displayconfig.log" &&
   grep -q "'is-builtin': True" "$OUT/displayconfig.log" &&
   grep -q "MODE1440_VERIFY_OK" "$OUT/displayconfig.log" &&
   grep -q "MODE1440_CAPTURE rc=0" "$OUT/displayconfig.log"; then
	result PASS edp-builtin-resolution "rc=$rc"
else
	result FAIL edp-builtin-resolution "rc=$rc"
fi
if [ $rc -eq 0 ] && grep -q "GAMMA_SET_OK" "$OUT/displayconfig.log" &&
   grep -q "GAMMA_GET_AFTER crtc=.*changed_R=True" "$OUT/displayconfig.log" &&
   grep -q "GAMMA_RESTORE_READBACK crtc=.*identical=True" "$OUT/displayconfig.log" &&
   grep -q "COLOR_ACTIVE" "$OUT/displayconfig.log" &&
   grep -q "NIGHTLIGHT_GAMMA active crtc=.*changed_from_before=True" "$OUT/displayconfig.log"; then
	result PASS color-gamma-nightlight "Mutter gamma 1024 entries + Night Light"
else
	result FAIL color-gamma-nightlight "see displayconfig.log"
fi

# Actual mode switch 1440x900 <-> 2880x1800 and restore.
user_cmd timeout 50 python3 -u /tmp/kepler-hw/kepler_resolution_test.py "$OUT/resolution" > "$OUT/resolution.log" 2>&1
rc=$?
if [ $rc -eq 0 ] && grep -q "MODE_APPLIED=.*MATCH=True" "$OUT/resolution.log" &&
   grep -q "MODE_RESTORED=.*MATCH=True" "$OUT/resolution.log"; then
	result PASS resolution-switch "see resolution.log"
else
	result FAIL resolution-switch "rc=$rc"
fi
cp "$OUT"/resolution-target.png "$OUT/resolution-target.png" 2>/dev/null || true

# OpenGL: Xwayland GLX forced to the NVIDIA GPU.
user_x11 env DRI_PRIME=pci-0000_01_00_0 __NV_PRIME_RENDER_OFFLOAD=1 \
	__GLX_VENDOR_LIBRARY_NAME=nvidia timeout 15 glxinfo -B > "$OUT/glxinfo.txt" 2>&1
rc=$?
user_x11 env DRI_PRIME=pci-0000_01_00_0 __NV_PRIME_RENDER_OFFLOAD=1 \
	__GLX_VENDOR_LIBRARY_NAME=nvidia XDG_CURRENT_DESKTOP=GNOME \
	/usr/bin/stdbuf -oL -eL /usr/bin/glxgears -info > "$OUT/glxgears.log" 2>&1 &
GPID=$!
sleep 4
capture_screen glxgears
sleep 1
pkill -TERM -u "$U" -x glxgears 2>/dev/null || true
sleep 1
pkill -KILL -u "$U" -x glxgears 2>/dev/null || true
wait "$GPID" 2>/dev/null || true
if [ $rc -eq 0 ] && grep -q "OpenGL renderer string: NVIDIA GeForce GT 750M" "$OUT/glxinfo.txt" &&
   grep -q "GL_RENDERER   = NVIDIA GeForce GT 750M" "$OUT/glxgears.log" &&
   grep -qE "[0-9]+ frames in" "$OUT/glxgears.log"; then
	result PASS opengl "glxinfo + glxgears NVIDIA"
else
	result FAIL opengl "glxinfo rc=$rc"
fi

# Vulkan: summary + vkcube on NVIDIA GPU via Xwayland.
user_cmd timeout 20 vulkaninfo --summary > "$OUT/vulkaninfo-summary.txt" 2>&1
rc=$?
user_x11 timeout 8 vkcube --gpu_number 1 --wsi xcb --c 10 > "$OUT/vkcube.log" 2>&1 &
VPID=$!
sleep 3
capture_screen vkcube
wait "$VPID" 2>/dev/null || true
if [ $rc -eq 0 ] &&
   grep -q "deviceName.*NVIDIA GeForce GT 750M" "$OUT/vulkaninfo-summary.txt" &&
   grep -q "driverInfo.*470.256.02" "$OUT/vulkaninfo-summary.txt" &&
   grep -q "Selected GPU 1: NVIDIA GeForce GT 750M" "$OUT/vkcube.log"; then
	result PASS vulkan "vulkaninfo + vkcube xcb GPU1 NVIDIA"
else
	result FAIL vulkan "vulkaninfo rc=$rc"
fi

# Rustmark: enumeration, shader validation, Vulkan + OpenGL visible renders.
user_cmd timeout 25 rustmark --list-gpus > "$OUT/rustmark-list.txt" 2>&1
rc_list=$?
user_cmd timeout 25 rustmark --check > "$OUT/rustmark-check.txt" 2>&1
rc_check=$?
for BE in vulkan gl; do
	JSON="$OUT/rustmark-$BE.json"
	LOG="$OUT/rustmark-$BE.log"
	user_x11 timeout 25 rustmark --gpu 0 --backend "$BE" --preset quick \
		--resolution 640x360 --window-size 1280x720 --duration 12 \
		--warmup 2 --json "$JSON" > "$LOG" 2>&1 &
	RPID=$!
	sleep 4
	capture_screen "rustmark-$BE"
	wait "$RPID" 2>/dev/null
	rc_be=$?
	if [ $rc_be -eq 0 ] && [ -s "$JSON" ] &&
	   python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); r=d["results"]; sys.exit(0 if r["frames"]>0 and r["average_fps"]>0 else 1)' "$JSON"; then
		result PASS "rustmark-$BE" "frames=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["results"]["frames"])' "$JSON")"
	else
		result FAIL "rustmark-$BE" "rc=$rc_be see $LOG"
	fi
done
if [ $rc_list -eq 0 ] && [ $rc_check -eq 0 ] &&
   grep -q "NVIDIA GeForce GT 750M.*0000:01:00.0" "$OUT/rustmark-list.txt" &&
   grep -q "Fragment: 12098 SPIR-V words OK" "$OUT/rustmark-check.txt"; then
	result PASS rustmark-enum "list-gpus + shader check"
else
	result FAIL rustmark-enum "list_rc=$rc_list check_rc=$rc_check"
fi

# CUDA: cuInit/context smoke + hashcat CUDA device enumeration and MD5 benchmark.
if [ -x /root/cudatest ]; then
	timeout 20 /root/cudatest > "$OUT/cuda-basic.log" 2>&1
	rc_cu=$?
else
	rc_cu=127
fi
if [ $rc_cu -eq 0 ] && grep -q "destroy 0" "$OUT/cuda-basic.log"; then
	result PASS cuda-basic "cuInit/cuCtxCreate/cuCtxDestroy"
else
	result FAIL cuda-basic "rc=$rc_cu"
fi
( cd /tmp && user_cmd timeout 30 hashcat -I ) > "$OUT/hashcat-I.log" 2>&1
rc_hi=$?
if [ $rc_hi -eq 0 ] && grep -q "NVIDIA GeForce GT 750M" "$OUT/hashcat-I.log" &&
   grep -q "Memory.Total...: 1999 MB" "$OUT/hashcat-I.log" &&
   grep -q "Clock..........: 925" "$OUT/hashcat-I.log"; then
	result PASS cuda-hashcat-info "hashcat -I NVIDIA CUDA device"
else
	result FAIL cuda-hashcat-info "rc=$rc_hi"
fi
( cd /tmp && user_cmd timeout 150 stdbuf -oL -eL hashcat --self-test-disable \
	-b -m 0 --backend-devices 1 ) > "$OUT/hashcat-bench.log" 2>&1
rc_hb=$?
if [ $rc_hb -eq 0 ] && grep -q "Device #1: NVIDIA GeForce GT 750M" "$OUT/hashcat-bench.log" &&
   grep -q "Speed.#1" "$OUT/hashcat-bench.log"; then
	result PASS cuda-hashcat-bench "MD5 $(grep -o 'Speed.#1.........:[^(]*' "$OUT/hashcat-bench.log" | head -1)"
else
	result FAIL cuda-hashcat-bench "rc=$rc_hb"
fi
record_health after-gnome

# ---- fbdev / KMS pattern sweep and direct gamma LUT ----------------------
stop_gnome
# Unbind fbcon so a repaint cannot overwrite the painted scanout buffer.
for v in /sys/class/vtconsole/vtcon*; do
	[ -e "$v/bind" ] || continue
	if grep -q "frame buffer" "$v/name" 2>/dev/null && [ "$(cat "$v/bind" 2>/dev/null)" = "1" ]; then
		echo 0 > "$v/bind" 2>/dev/null || true
	fi
done
[ -w /sys/class/graphics/fb0/blank ] && echo 0 > /sys/class/graphics/fb0/blank 2>/dev/null || true
timeout 30 python3 /tmp/kepler-hw/kepler_fb_commit.py > "$OUT/fb-commit.log" 2>&1
rc_fbc=$?
if [ $rc_fbc -eq 0 ] && grep -q "FBIOPUT_VSCREENINFO ok" "$OUT/fb-commit.log"; then
	result PASS kms-fbdev-commit "fb0 forced mode"
else
	result FAIL kms-fbdev-commit "rc=$rc_fbc"
fi

: > "$PROUT"
shotppm "$FRAMES/camfull-white-1.ppm" >/dev/null 2>&1 || true
phase() {
	name=$1; pattern=$2; hold=$3
	echo "phase $name start $(date -Is)" >> "$PROUT"
	python3 /tmp/kepler-hw/fb_tiled_paint.py /dev/fb0 --layout linear --pattern "$pattern" >> "$PROUT" 2>&1
	echo "phase $name painted $(date -Is) landed=auto" >> "$PROUT"
	i=1
	while [ $i -le 2 ]; do
		shotppm "$FRAMES/camfull-$name-$i.ppm"
		echo "camfull-$name-$i $(date -Is) $(stat -c %s "$FRAMES/camfull-$name-$i.ppm" 2>/dev/null || echo missing)" >> "$PROUT"
		i=$((i+1))
		sleep 1
	done
	[ "$hold" -gt 0 ] && sleep "$hold"
	echo "phase $name end $(date -Is)" >> "$PROUT"
}

phase white white 1
phase black black 1
phase bars bars 2
phase bw bw 2
phase rainbow rainbow 2
phase grayscale grayscale 2
phase gradient gradient 2
phase ch32 checker 2
phase ch16 checker16 2
phase xs04 xstripe4 2
phase xs08 xstripe8 2
phase xs16 xstripe16 2
phase ys04 ystripe4 2
phase ys08 ystripe8 2
phase ys16 ystripe16 2
phase ys32 ystripe32 2
phase ys64 ystripe64 2
phase ruler ruler 2
phase bottom bottom 2
phase bottomrows bottomrows 2
phase gobrows gobrows 2
phase padmagenta padmagenta 2
phase barsfin bars 3
pretty "PATTERNS done frames=$(ls -1 "$FRAMES"/camfull-*.ppm 2>/dev/null | wc -l)"
if [ "$(ls -1 "$FRAMES"/camfull-*.ppm 2>/dev/null | wc -l)" -eq 46 ]; then
	result PASS kms-patterns "23 phases x 2 camera frames"
else
	result FAIL kms-patterns "expected 46 frames"
fi

# Color correction: direct DRM legacy gamma LUT 1.0 -> 2.2 -> 1.0.
# First install a neutral legacy ramp: the compositor may have left its
# 1024-entry calibration LUT active in the head, which the legacy 256-entry
# call replaces.
/tmp/kepler-hw/gamma_set "$DRM_NODE" 1.0 > "$OUT/gamma-neutral.log" 2>&1
python3 /tmp/kepler-hw/fb_tiled_paint.py /dev/fb0 --layout linear --pattern grayscale > "$OUT/gamma-paint.log" 2>&1
sleep 2
shotjpg "$OUT/gamma-before.jpg"
/tmp/kepler-hw/gamma_set "$DRM_NODE" 2.2 > "$OUT/gamma-apply.log" 2>&1
sleep 1
shotjpg "$OUT/gamma-dark.jpg"
/tmp/kepler-hw/gamma_set "$DRM_NODE" 1.0 > "$OUT/gamma-restore.log" 2>&1
sleep 1
shotjpg "$OUT/gamma-restored.jpg"
if grep -q "getgamma=0" "$OUT/gamma-apply.log" && grep -q "setgamma=0" "$OUT/gamma-apply.log" &&
   grep -q "rmid=14386" "$OUT/gamma-apply.log" &&
   grep -q "rmid=32896" "$OUT/gamma-restore.log"; then
	result PASS color-gamma-lut "DRM 256-entry gamma 2.2 then 1.0"
else
	result FAIL color-gamma-lut "see gamma-apply.log/gamma-restore.log"
fi

# ---- Real S3 suspend/resume ----------------------------------------------
python3 /tmp/kepler-hw/fb_tiled_paint.py /dev/fb0 --layout linear --pattern bars > "$OUT/s3-paint.log" 2>&1
sleep 1
shotjpg "$OUT/s3-before.jpg"
BOOT_BEFORE=$(cat /proc/sys/kernel/random/boot_id)
UP_BEFORE=$(cut -d' ' -f1 /proc/uptime)
TAINT_BEFORE=$(cat /proc/sys/kernel/tainted)
PM_ASYNC_OLD=$(cat /sys/power/pm_async 2>/dev/null || echo 1)
sync
# efivarfs must not stay mounted in any process namespace or suspend blocks.
SEEN=""
for pid in /proc/[0-9]*; do
	p=${pid#/proc/}
	[ "$(cat /proc/$p/comm 2>/dev/null)" = kdevtmpfs ] && continue
	ns=$(readlink /proc/$p/ns/mnt 2>/dev/null) || continue
	case " $SEEN " in *" $ns "*) continue ;; esac
	SEEN="$SEEN $ns"
	timeout 2 nsenter -t "$p" -m umount /sys/firmware/efi/efivars 2>/dev/null || true
done
timeout 2 umount /sys/firmware/efi/efivars 2>/dev/null || true
echo none > /sys/power/pm_test 2>/dev/null || true
echo 0 > /sys/power/pm_async 2>/dev/null || true
echo 0 > /sys/class/rtc/rtc0/wakealarm 2>/dev/null || true
echo +20 > /sys/class/rtc/rtc0/wakealarm 2>/dev/null || true
pretty "S3 armed wakealarm=$(cat /sys/class/rtc/rtc0/wakealarm 2>/dev/null) before_boot=$BOOT_BEFORE up=$UP_BEFORE"
python3 - <<'PY' >/dev/null 2>&1 &
import os, time
time.sleep(180)
fd = os.open('/dev/port', os.O_RDWR)
os.pwrite(fd, b'\x02', 0xcf9)
time.sleep(0.05)
os.pwrite(fd, b'\x06', 0xcf9)
PY
CF9PID=$!
sync
timeout 90 sh -c 'echo mem > /sys/power/state'
S3RC=$?
kill "$CF9PID" 2>/dev/null || true
sleep 2
BOOT_AFTER=$(cat /proc/sys/kernel/random/boot_id)
UP_AFTER=$(cut -d' ' -f1 /proc/uptime)
TAINT_AFTER=$(cat /proc/sys/kernel/tainted)
[ -n "$PM_ASYNC_OLD" ] && echo "$PM_ASYNC_OLD" > /sys/power/pm_async 2>/dev/null || true
if ! grep -q ' /sys/firmware/efi/efivars ' /proc/mounts 2>/dev/null; then
	mount -t efivarfs efivarfs /sys/firmware/efi/efivars 2>/dev/null || true
fi
shotjpg "$OUT/s3-after.jpg"
dmesg | tail -n 500 > "$OUT/dmesg-s3.txt" 2>&1
pretty "S3 rc=$S3RC before_boot=$BOOT_BEFORE after_boot=$BOOT_AFTER before_up=$UP_BEFORE after_up=$UP_AFTER taint_before=$TAINT_BEFORE taint_after=$TAINT_AFTER"
if [ "$S3RC" -eq 0 ] && [ "$BOOT_BEFORE" = "$BOOT_AFTER" ] &&
   [ "$TAINT_BEFORE" = "$TAINT_AFTER" ] &&
   awk -v a="$UP_BEFORE" -v b="$UP_AFTER" 'BEGIN{exit !(b > a + 10)}' &&
   grep -q "Kepler B1 restored after resume" "$OUT/dmesg-s3.txt" &&
   grep -q "PM: suspend exit" "$OUT/dmesg-s3.txt"; then
	result PASS suspend-resume "same boot_id, uptime +$(awk -v a="$UP_BEFORE" -v b="$UP_AFTER" 'BEGIN{printf "%.0f", b-a}')s"
else
	result FAIL suspend-resume "rc=$S3RC boot_same=$([ "$BOOT_BEFORE" = "$BOOT_AFTER" ] && echo yes || echo no) taint_same=$([ "$TAINT_BEFORE" = "$TAINT_AFTER" ] && echo yes || echo no)"
fi
record_health after-s3

# ---- Restart desktop after S3 and verify it still works -----------------
start_gnome
if session_env_ok && pgrep -u "$U" -x gnome-shell >/dev/null 2>&1; then
	result PASS gnome-post-s3 "wayland=$(ls -1 /run/user/$U/wayland-? 2>/dev/null | head -1)"
else
	result FAIL gnome-post-s3 "no wayland session"
fi
capture_screen gnome-post-s3
user_cmd timeout 50 python3 -u /tmp/kepler-hw/kepler_resolution_test.py "$OUT/post-s3-resolution" > "$OUT/post-s3-resolution.log" 2>&1
rc=$?
if [ $rc -eq 0 ] && grep -q "BUILTIN=True" "$OUT/post-s3-resolution.log" &&
   grep -q "MODE_APPLIED=.*MATCH=True" "$OUT/post-s3-resolution.log"; then
	result PASS resolution-post-s3 "eDP-1 builtin + mode switch after resume"
else
	result FAIL resolution-post-s3 "rc=$rc"
fi
user_x11 timeout 25 rustmark --gpu 0 --backend vulkan --preset quick \
	--resolution 640x360 --window-size 1280x720 --duration 5 --warmup 1 \
	--json "$OUT/rustmark-vulkan-post-s3.json" > "$OUT/rustmark-vulkan-post-s3.log" 2>&1
rc=$?
if [ $rc -eq 0 ] && python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); r=d["results"]; sys.exit(0 if r["frames"]>0 and r["average_fps"]>0 else 1)' "$OUT/rustmark-vulkan-post-s3.json"; then
	result PASS rustmark-vulkan-post-s3 "frames=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["results"]["frames"])' "$OUT/rustmark-vulkan-post-s3.json")"
else
	result FAIL rustmark-vulkan-post-s3 "rc=$rc"
fi
record_health end
bl_set "$BLORIG"
[ -n "$DEADMAN" ] && systemctl stop "$DEADMAN.service" 2>/dev/null || true
pretty "SUITE_DONE fail=$FAIL out=$OUT"
exit "$([ "$FAIL" -eq 0 ] && echo 0 || echo 1)"
