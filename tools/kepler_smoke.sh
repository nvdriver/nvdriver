#!/usr/bin/env bash
# Live Milestone 4 smoke test on a GK104 inside a passthrough VM.
# POSTs the card with nouveau, loads nvidia_rs, runs the R470 userspace tests,
# unloads. Stops at the first failure and leaves the machine as it is.
#
# Usage (from a built tree): tools/kepler_smoke.sh [PCI_BDF]
#   CYCLES=N     load, test and unload nvidia_rs N times (default 1)
#   SKIP_POST=1  do not load nouveau; the card is already POSTed in this boot
#   MODESET_TEST=S  show colour bars on the DisplayPort monitor for S seconds
#                   while nvidia_rs loads
#   PSTATE=0f    test only: have nouveau reclock to this level before unloading
#                (retrains memory; can hang the card)
#   DISPLAY_CYCLES=N  load nvidia_rs_kepler_drm and turn the display on with a
#                modetest pattern and off again, once and then N more times
#                (HOLD=seconds each, default 5); needs someone at the monitor
#   CONSOLE=S    load the display module with its text console for S seconds,
#                write numbered lines to tty1, unload; needs someone at the monitor
#   FLIP_PROBE="L1 L2"  with CONSOLE: the flip-latch experiment aimed at scanlines L1, L2 (debugfs
#                kepler_flip_probe); read the logged numbers and watch the screen with a camera
#   SUSPEND_TEST=real  as 1 but a real suspend to RAM; the host must wake the guest (virsh dompmwakeup).
#   SUSPEND_TEST=1  with CONSOLE: run the devices' suspend and resume callbacks (pm_test=devices,
#                the machine does not power down) and check the display goes off and comes back
#   FLIP_TEST=S  with DISPLAY_CYCLES: run modetest -v for S seconds (page flips at
#                every vblank) and check the flip rate it prints
#   TEAR_CHECK=1 with FLIP_TEST: capture the head CRC of every scanned frame while two pictures flip, and
#                require at most two distinct values (no torn frame); COMPUTE_DURING=1 adds compute
#   KEEP_DISPLAY=1  keep the text console up through the compute steps of every
#                cycle, redrawing it all the while; needs someone at the monitor
#   QUIET=1      with KEEP_DISPLAY: leave the console idle (nothing redrawn) while
#                compute runs, to tell the cost of a lit display from that of copying
#   OUTPUT=dvi   with the display modes: drive the DVI output (default DisplayPort);
#                the monitor on it must be the one you watch
#   LATE_REPLUG=1  with KEEP_DISPLAY: start every cycle with the monitor unplugged; compute runs
#                until it is plugged back in (COMPUTE_SECS, default 150), then once more
#   RULER=1      with CONSOLE or KEEP_DISPLAY: fill the text screen with a ruler
#                (tools/kepler_text_ruler.py) and hold it RULER_HOLD seconds
#                (default 45) so it can be photographed
#   BAR1_COPY=0  copy the screen through the PRAMIN window only (compare with BAR1)
#   WC_BENCH=1   at probe, time writes of unused video memory through the BAR0
#                window and through BAR1 write-combined (logs "wc bench")
#   DEMO_SUITE=D also run NVIDIA's deviceQuery and bandwidthTest from D
#                (extras/demo_suite of the CUDA 11.4 toolkit)
set -uo pipefail
# The terminal, kept for the exit handler: show_ruler redirects stdout to a log file.
exec 3>&1

BDF=${1:-0000:05:00.0}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
USERSPACE=${USERSPACE:-/opt/r470-userspace}
LIB=$USERSPACE/usr/lib/x86_64-linux-gnu
LOG=${LOG:-$HOME/kepler-smoke/$(date +%Y%m%d-%H%M%S)}
mkdir -p "$LOG"

fault() { sudo -n dmesg | grep -E 'BUG:|Oops:|rust_begin_unwind|hung task|blocked for more than|WARNING: CPU|fallen off|AER:.*(Uncorrected|Fatal)'; }

card_ok() { [ "$(sudo -n head -c2 "/sys/bus/pci/devices/$BDF/config" | od -An -tx1 | tr -d ' ')" = de10 ]; }

die() {
    echo "FAIL $1"
    # Stop what this run started in the background (samplers, compute loops) and wait for exit.
    cleanup_bg
    # A suspend test that died may have left pm_test on "devices".
    [ -z "${SUSPEND_TEST:-}" ] || timeout 5 sudo -n sh -c 'echo none >/sys/power/pm_test' 2>/dev/null
    sudo -n dmesg > "$LOG/dmesg.txt"
    fault | tail -5
    echo "logs: $LOG"
    exit 1
}

# Health checks from AGENTS.md section 2: no oops/warn taint, no stuck GPU tasks.
healthy() {
    [ $(($(cat /proc/sys/kernel/tainted) & (128 | 512))) -eq 0 ] &&
        ! ps -eo stat,comm | grep -E '^D.*(nv_open_q|nvidia|nouveau|modprobe|insmod|rmmod|python3)' >/dev/null
}

# step NAME SECONDS COMMAND...  Foreground, with its own timeout. A timeout is a
# stop signal, never a retry.
step() {
    local name=$1 limit=$2
    shift 2
    healthy || die "$name: kernel unhealthy before step"
    echo "RUN  $name" | tee -a "$LOG/steps.log"
    sync
    timeout -k 5 "$limit" "$@" </dev/null >"$LOG/$name.log" 2>&1 ||
        die "$name: rc=$? $(tail -3 "$LOG/$name.log")"
    fault >/dev/null && die "$name: kernel fault"
    healthy || die "$name: kernel unhealthy after step"
    card_ok || die "$name: card no longer answers on PCI"
    echo "PASS $name" | tee -a "$LOG/steps.log"
}

SMI=$(find "$USERSPACE" -name nvidia-smi -type f -perm -u+x | head -1)
[ -n "$SMI" ] || die "preflight: nvidia-smi not found under $USERSPACE"
[ -f "$ROOT/kernel-open/nvidia_rs.ko" ] || die "preflight: module not built"
modinfo -p "$ROOT/kernel-open/nvidia_rs.ko" | grep '^kepler_bar1_copy:' >/dev/null ||
    die "preflight: nvidia_rs.ko lacks Kepler runtime support (requires the Kepler runtime branch/hooks)"
lsmod | grep -E '^(nouveau|nvidia)' >/dev/null && die "preflight: a GPU module is already loaded; reboot first"
card_ok || die "preflight: card does not answer on PCI"
case "${CYCLES:-1}" in
    ''|*[!0-9]*) die "preflight: CYCLES must be a positive integer" ;;
esac
CYCLES=$((10#${CYCLES:-1}))
[ "$CYCLES" -ge 1 ] || die "preflight: CYCLES must be a positive integer"
for _v in MODESET_TEST FLIP_TEST CONSOLE DISPLAY_CYCLES; do
    eval "_val=\${$_v-}"
    if [ -n "$_val" ]; then
        case "$_val" in
            *[!0-9]*) die "preflight: $_v must be a nonnegative integer" ;;
        esac
        eval "$_v=\$((10#\$_val))"
    fi
done
for g in kepler_cuda_probe.py kepler_device_query.py kepler_bandwidth.py; do
    [ -f "$ROOT/tools/$g" ] || die "preflight: $ROOT/tools/$g not found"
done
if [ -n "${DEMO_SUITE:-}" ]; then
    # env -C changes directory before the suite runs, so the suite path must be absolute.
    DEMO_SUITE=$(cd "$DEMO_SUITE" && pwd) || die "preflight: DEMO_SUITE is not a directory"
fi
if [ -n "${COMPUTE_DURING:-}" ] && [ -z "${FLIP_TEST:-}" ]; then
    die "preflight: COMPUTE_DURING requires FLIP_TEST"
fi
if [ -n "${TEAR_CHECK:-}" ] && [ -z "${FLIP_TEST:-}" ]; then
    die "preflight: TEAR_CHECK requires FLIP_TEST"
fi
if [ -n "${FLIP_TEST:-}" ] && [ -z "${DISPLAY_CYCLES:-}" ]; then
    die "preflight: FLIP_TEST requires DISPLAY_CYCLES"
fi
if [ -n "${SUSPEND_TEST:-}" ] && [ -z "${CONSOLE:-}" ]; then
    die "preflight: SUSPEND_TEST requires CONSOLE"
fi
if [ -n "${FLIP_PROBE:-}" ] && [ -z "${CONSOLE:-}" ]; then
    die "preflight: FLIP_PROBE requires CONSOLE"
fi
if [ -n "${LATE_REPLUG:-}" ] && [ -z "${KEEP_DISPLAY:-}" ]; then
    die "preflight: LATE_REPLUG requires KEEP_DISPLAY"
fi
if [ -n "${DISPLAY_CYCLES:-}${CONSOLE:-}${KEEP_DISPLAY:-}" ]; then
    command -v modetest >/dev/null || die "preflight: modetest not installed (libdrm-tests)"
    [ -f "$ROOT/kernel-open/nvidia_rs_kepler_drm.ko" ] || die "preflight: display module not built"
fi

# Numbered lines on tty1 while the flag file is there, so that the console keeps
# copying to the screen while compute runs. Any exit or signal stops background
# jobs and removes the flag.
SCROLLING=$LOG/scrolling
cleanup_bg() {
    local bg
    bg=$(jobs -p)
    if [ -n "$bg" ]; then
        kill $bg 2>/dev/null
        wait $bg 2>/dev/null
    fi
}
cleanup() {
    [ -z "${RULER_STEP_LOG:-}" ] || [ ! -s "$RULER_STEP_LOG" ] || cat "$RULER_STEP_LOG" >&3
    cleanup_bg
    rm -f "$SCROLLING"
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
scroll_console() {
    local n=0
    while [ -e "$SCROLLING" ] && sleep 0.1; do
        n=$((n + 1))
        echo "cycle $1 line $n: compute is running with the picture up"
    done | sudo -n tee /dev/tty1 >/dev/null
}

# Which output the display module drives, and what its log shows for it: DVI
# has no lane status to report.
case "${OUTPUT:-dp}" in
    dp) DRM_ARGS="output=0"; LANE_STATUS=0x017777 ;;
    dvi) DRM_ARGS="output=1"; LANE_STATUS=0x000000 ;;
    *) die "preflight: OUTPUT must be dp or dvi" ;;
esac

# Fills the text console with a ruler and holds it, for a photograph.
# Keep all harness messages in steps.log so running on tty1 cannot scroll the ruler.
show_ruler() {
    [ -n "${RULER:-}" ] || return 0
    local slog=$LOG/$1.step.log
    RULER_STEP_LOG=$slog
    step "$1" 30 sudo -n python3 "$ROOT/tools/kepler_text_ruler.py" /dev/tty1 >"$slog" 2>&1 ||
        die "$1: could not run the ruler step (log $slog)"
    RULER_STEP_LOG=""
    cat "$LOG/$1.log" >>"$LOG/steps.log"
    echo "holding the ruler for ${RULER_HOLD:-45} s" >>"$LOG/steps.log"
    sleep "${RULER_HOLD:-45}"
}

# The display driver's log lines of this boot that match $1.
drm_lines() { sudo -n dmesg | grep "kepler_disp.*\[drm\] $1"; }

# One on/off cycle: modetest shows its pattern until it reads a line, then
# closing the device turns the output off. The driver's log is the evidence.
show_pattern() {
    local name=$1 connector=$2 mode=$3 on off line
    on=$(drm_lines 'enabled ' | wc -l)
    off=$(drm_lines 'disabled (0)' | wc -l)
    step "$name" $((${HOLD:-5} + 60)) sh -c \
        "(sleep ${HOLD:-5}; echo) | sudo -n modetest -M nvidia-rs-kepler -s $connector:$mode"
    [ "$(drm_lines 'enabled ' | wc -l)" -eq $((on + 1)) ] || die "$name: the display was not enabled"
    [ "$(drm_lines 'disabled (0)' | wc -l)" -eq $((off + 1)) ] || die "$name: not disabled cleanly"
    line=$(drm_lines 'enabled ' | tail -1)
    echo "$line" >>"$LOG/steps.log"
    # Before compute opens the GPU, BAR1 is free and the picture must go through it.
    [ "${BAR1_COPY:-1}" = 0 ] || drm_lines 'full picture copied' | tail -1 | grep -q 'via BAR1' || [ -n "${ALLOW_WINDOW:-}" ] ||
        die "$name: the picture did not go through BAR1: $(drm_lines 'full picture copied' | tail -1)"
    # All four lanes locked and aligned (DisplayPort), the head scanning, the channel drained.
    [[ $line =~ DPCD\ 0x202\.\.4=${LANE_STATUS}\ scanline\ ([0-9]+)\ then\ ([0-9]+),\ core\ GET=(0x[0-9a-f]+)\ PUT=(0x[0-9a-f]+) ]] &&
        [ "${BASH_REMATCH[1]}" != "${BASH_REMATCH[2]}" ] &&
        [ "${BASH_REMATCH[3]}" = "${BASH_REMATCH[4]}" ] || die "$name: bad evidence: $line"
}

# PMC_ENABLE of a card that has had a full reset and not been initialised since.
# Anything else means another driver's state survived; restart the VM.
cold() {
    sudo -n python3 -c 'import ctypes, mmap, sys
with open(f"/sys/bus/pci/devices/{sys.argv[1]}/resource0", "r+b", buffering=0) as f:
    m = mmap.mmap(f.fileno(), 0x1000)
    v = ctypes.c_uint32.from_buffer(m, 0x200).value
print(f"PMC_ENABLE={v:#010x}")
sys.exit(v != 0xd0002020)' "$BDF"
}

if [ "${SKIP_POST:-0}" != 1 ]; then
    cold | tee -a "$LOG/steps.log" || die "preflight: card was not reset since it was last initialised"
    step post_nouveau 30 sudo -n modprobe nouveau modeset=1
    sleep 3
    # What nouveau detects on each connector: the reference for our own probe.
    for c in /sys/class/drm/card*-*; do
        echo "${c##*/} $(cat "$c/status") edid=$(wc -c <"$c/edid")B sha=$(sha256sum <"$c/edid" | cut -c1-16)"
    done >"$LOG/connectors.log" 2>&1
    # nouveau's view of the clocks the card was left at (the "AC:" line). Read only.
    sudo -n sh -c 'cat /sys/kernel/debug/dri/*/pstate' >"$LOG/pstate.log" 2>&1
    if [ -n "${PSTATE:-}" ]; then
        step set_pstate 60 sudo -n sh -c "set -- /sys/kernel/debug/dri/*/pstate; echo $PSTATE > \$1"
        sleep 2
        step read_pstate 10 sudo -n sh -c 'set -- /sys/kernel/debug/dri/*/pstate; cat $1'
        cat "$LOG/read_pstate.log"
    fi
    step unbind_nouveau 30 sudo -n sh -c "echo $BDF > /sys/bus/pci/drivers/nouveau/unbind"
    step remove_nouveau 30 sudo -n modprobe -r nouveau
fi
for i in $(seq 1 "${CYCLES:-1}"); do
    shown=$(sudo -n dmesg | grep -c 'Kepler display test showed')
    step "c${i}_load_nvidia_rs" $((90 + 2 * ${MODESET_TEST:-0})) sudo -n insmod "$ROOT/kernel-open/nvidia_rs.ko" \
        "pci_target=$BDF" driver_version=470.256.02 compat_chardev_major=1 uvm_sysfs_compat=1 \
        "kepler_modeset_test_s=${MODESET_TEST:-0}" "kepler_wc_bench=${WC_BENCH:-0}" \
        "kepler_bar1_copy=${BAR1_COPY:-1}"
    sleep 2
    (sensors 2>&1; head -n 1 /sys/class/hwmon/hwmon*/name /sys/class/hwmon/hwmon*/temp1_* /sys/class/hwmon/hwmon*/power1_* 2>&1) >"$LOG/c${i}_sensors.log" || true
    if [ "${WC_BENCH:-0}" = 1 ]; then
        sudo -n dmesg | grep 'wc bench' | tail -2 | tee -a "$LOG/steps.log"
    fi
    if [ "${MODESET_TEST:-0}" -gt 0 ]; then
        sudo -n dmesg | grep 'Kepler display test' | tail -3 | tee -a "$LOG/steps.log"
        # An earlier load's result in the same boot must not count as this one's.
        [ "$(sudo -n dmesg | grep -c 'Kepler display test showed')" -gt "$shown" ] ||
            die "c${i}: this load logged no display test result"
        sudo -n dmesg | grep 'Kepler display test showed' | tail -1 |
            grep -q 'off: stage=0 ' || die "c${i}: display test did not pass"
    fi
    # A card that lost its POST reports pfb_in_reset instead of its VRAM size.
    sudo -n dmesg | grep 'Kepler GK104 (chip_id' | tail -1 | grep -q 'VRAM=4096 MiB' ||
        die "c${i}: card is not POSTed"
    if [ -n "${DISPLAY_CYCLES:-}" ]; then
        # Without the console, so that closing modetest turns the output off.
        step "c${i}_load_kepler_drm" 60 sudo -n insmod "$ROOT/kernel-open/nvidia_rs_kepler_drm.ko" console=0 $DRM_ARGS
        step "c${i}_modes" 30 sudo -n modetest -M nvidia-rs-kepler -c
        connector=$(awk '$3 == "connected" { print $1; exit }' "$LOG/c${i}_modes.log")
        mode=$(awk '$1 == "#0" { print $2; exit }' "$LOG/c${i}_modes.log")
        [ -n "$connector" ] && [ -n "$mode" ] || die "c${i}: no connected monitor in modetest"
        for n in $(seq 0 "$DISPLAY_CYCLES"); do
            show_pattern "c${i}_show$n" "$connector" "$mode"
        done
        if [ -n "${FLIP_TEST:-}" ]; then
            # modetest -v flips a frame buffer at every vblank and prints the rate; it stops
            # at any input, so give it a stdin that stays open.
            crc_pid=""
            compute_pid=""
            if [ -n "${TEAR_CHECK:-}" ]; then
                [ "$FLIP_TEST" -ge 8 ] || die "TEAR_CHECK=1 requires FLIP_TEST>=8 (2s settle + 3s CRC window)"
                # While modetest flips two different pictures at 60 Hz, capture the CRC of every
                # scanned frame for 3 s: a torn frame would be a CRC of its own.
                # The capture starts 2 s after modetest has lit the screen (slow on DVI, whose
                # detect reads the EDID), not after a fixed delay.
                lit_before=$(drm_lines 'enabled ' | wc -l)
                crc_before=$(drm_lines 'crc: entries' | wc -l)
                ( lit=0
                  for _ in $(seq 120); do
                      if [ "$(drm_lines 'enabled ' | wc -l)" -gt "$lit_before" ]; then
                          lit=1
                          break
                      fi
                      sleep 0.5
                  done
                  [ "$lit" -eq 1 ] || exit 1
                  sleep 2; sudo -n sh -c 'set -- /sys/kernel/debug/dri/*/kepler_crc; echo 1 > "$1"' || exit 1
                  sleep 3
                  pgrep -x modetest >/dev/null || {
                      sudo -n sh -c 'set -- /sys/kernel/debug/dri/*/kepler_crc; echo 0 > "$1"' 2>/dev/null
                      exit 1
                  }
                  sudo -n sh -c 'set -- /sys/kernel/debug/dri/*/kepler_crc; echo 0 > "$1"' || exit 1 ) &
                crc_pid=$!
            fi
            if [ -n "${COMPUTE_DURING:-}" ]; then
                # Compute at the same time (BAR1 bound, the RM locks busy): the pictures must
                # still arrive whole. Forward TERM to the active timeout child since GNU timeout
                # places itself in its own process group.
                sudo -n ln -sf /dev/nvidia-rs-uvm /dev/nvidia-uvm
                ( p=""
                  trap '[ -z "$p" ] || { kill "$p" 2>/dev/null; wait "$p" 2>/dev/null; }; exit 1' TERM
                  for _ in $(seq 8); do
                      timeout -k 5 90 env LD_LIBRARY_PATH="$LIB" python3 "$ROOT/tools/kepler_bandwidth.py" &
                      p=$!
                      wait "$p" || exit 1
                      p=""
                  done >"$LOG/c${i}_flip_compute.log" 2>&1 ) &
                compute_pid=$!
            fi
            step "c${i}_flip" $((FLIP_TEST + 60)) sh -c \
                "sleep $((FLIP_TEST + 5)) | sudo -n timeout $FLIP_TEST stdbuf -oL -eL modetest -M nvidia-rs-kepler -s $connector:$mode -v; [ \$? -eq 124 ]"
            # Both background jobs must finish cleanly before the module can be unloaded.
            if [ -n "$compute_pid" ]; then
                wait "$compute_pid" || die "c${i}: compute failed while the pictures flipped"
            fi
            if [ -n "$crc_pid" ]; then
                wait "$crc_pid" || die "c${i}: the CRC capture failed"
            fi
            rates=$(grep -o 'freq: [0-9.]*' "$LOG/c${i}_flip.log" | awk '{print $2}')
            echo "flip rates (Hz): $(echo $rates)" | tee -a "$LOG/steps.log"
            [ -n "$rates" ] || die "c${i}: modetest -v reported no flip rate"
            echo "$rates" | awk '$1 < 20 || $1 > 130 { bad = 1 } END { exit bad }' ||
                die "c${i}: flip rate outside 20-130 Hz"
            if [ -n "${TEAR_CHECK:-}" ]; then
                crc_after=$(drm_lines 'crc: entries' | wc -l)
                [ "$crc_after" -gt "$crc_before" ] || die "c${i}: no new CRC summary captured during flip test"
                crc_line=$(drm_lines 'crc: entries' | tail -1)
                echo "$crc_line" | tee -a "$LOG/steps.log"
                entries=$(echo "$crc_line" | sed -n 's/.*entries=\([0-9]*\).*/\1/p')
                [ -n "$entries" ] && [ "$entries" -ge 30 ] || die "c${i}: insufficient CRC entries ($entries) for 3s flip window"
                n=$(echo "$crc_line" | sed -n 's/.*distinct=\([0-9]*\).*/\1/p')
                [ -n "$n" ] && [ "$n" -le 2 ] || die "c${i}: $n distinct frames while flipping two pictures (a torn frame?)"
            fi
            [ -z "$(drm_lines 'copy to the screen failed')" ] || die "c${i}: a copy to the screen failed"
        fi
        drm_lines 'full picture copied' | tail -1 | tee -a "$LOG/steps.log"
        step "c${i}_remove_kepler_drm" 60 sudo -n rmmod nvidia_rs_kepler_drm
    fi
    if [ -n "${CONSOLE:-}" ]; then
        on=$(drm_lines 'enabled ' | wc -l)
        off=$(drm_lines 'disabled (0)' | wc -l)
        step "c${i}_load_console" 60 sudo -n insmod "$ROOT/kernel-open/nvidia_rs_kepler_drm.ko" $DRM_ARGS
        sleep 3
        [ "$(drm_lines 'enabled ' | wc -l)" -eq $((on + 1)) ] || die "c${i}: the console did not light the display"
        sudo -n sh -c 'printf "\033[2J\033[H" >/dev/tty1'
        step "c${i}_console_text" $((CONSOLE + 120)) sh -c \
            "sudo -n chvt 1 && for n in \$(seq 1 100); do echo \"kepler console line \$n: ABCDEFGHIJ abcdefghij 0123456789\"; sleep 0.1; done | sudo -n tee /dev/tty1 && sleep $CONSOLE"
        if [ -n "${FLIP_PROBE:-}" ]; then
            # Experiment (plan/12, step 0): flip between two buffers aimed at each scanline in
            # FLIP_PROBE ("600 1225"), 200 kicks (a few seconds) each, 6 s apart for a camera.
            # An entry "600:1215" also sets PROBE_DEADLINE 1215 (the latch-deadline mode).
            for entry in $FLIP_PROBE; do
                line=${entry%%:*}
                dl=${entry#*:}
                [ "$dl" = "$entry" ] && dl=${PROBE_DEADLINE:-4294967295}
                sleep 3
                step "c${i}_flip_probe_${line}_$dl" 60 sudo -n sh -c \
                    "set -- /sys/kernel/debug/dri/*/kepler_flip_probe; echo '$line ${PROBE_KICKS:-200} ${PROBE_GAP:-0} ${PROBE_CRC:-0} $dl' > \$1"
                echo "flip_probe_${line}_$dl done at $(date +%T)" | tee -a "$LOG/steps.log"
            done
            sleep 6
            drm_lines 'flip probe' | tee -a "$LOG/steps.log"
        fi
        if [ -n "${SUSPEND_TEST:-}" ]; then
            # Devices go through their suspend and resume callbacks and the machine wakes
            # after a few seconds without ever powering down (pm_test=devices).
            on=$(drm_lines 'enabled ' | wc -l)
            off=$(drm_lines 'disabled (0)' | wc -l)
            if [ "$SUSPEND_TEST" = real ]; then
                # Suspend to RAM for real (the VM's S3). Something outside the guest has to wake
                # it again, e.g. `virsh dompmwakeup` on the host once the domain is pmsuspended.
                step "c${i}_suspend" 600 sudo -n sh -c 'echo none >/sys/power/pm_test; echo mem >/sys/power/state'
                # Did the card keep its state? Recorded before the display check below can fail.
                timeout 10 sudo -n python3 "$ROOT/tools/kepler_post_state.py" 2>&1 |
                    tee -a "$LOG/steps.log" || true
            else
                step "c${i}_suspend" 180 sudo -n sh -c \
                    'echo devices >/sys/power/pm_test && echo freeze >/sys/power/state; rc=$?; echo none >/sys/power/pm_test || rc=1; exit $rc'
            fi
            sleep 5
            [ "$(drm_lines 'disabled (0)' | wc -l)" -gt "$off" ] || die "c${i}: the display was not turned off for suspend"
            [ "$(drm_lines 'enabled ' | wc -l)" -gt "$on" ] || die "c${i}: the display was not lit again after resume"
            sudo -n sh -c 'echo "kepler console: back after suspend and resume" >/dev/tty1'
            sleep 5
        fi
        [ -z "$(drm_lines 'copy to the screen failed')" ] || die "c${i}: a copy to the screen failed"
        [ "${BAR1_COPY:-1}" = 0 ] || drm_lines 'full picture copied' | tail -1 | grep -q 'via BAR1' || [ -n "${ALLOW_WINDOW:-}" ] ||
            die "c${i}: the console picture did not go through BAR1"
        show_ruler "c${i}_ruler"
        # Taken again here: the suspend's own disable event must not count as this unload's.
        off=$(drm_lines 'disabled (0)' | wc -l)
        step "c${i}_remove_console" 60 sudo -n rmmod nvidia_rs_kepler_drm
        [ "$(drm_lines 'disabled (0)' | wc -l)" -gt "$off" ] || die "c${i}: not disabled cleanly"
    fi
    if [ -n "${KEEP_DISPLAY:-}" ]; then
        on=$(drm_lines 'enabled ' | wc -l)
        off=$(drm_lines 'disabled (0)' | wc -l)
        step "c${i}_load_picture" 60 sudo -n insmod "$ROOT/kernel-open/nvidia_rs_kepler_drm.ko" $DRM_ARGS
        sleep 2
        if [ -n "${LATE_REPLUG:-}" ]; then
            # A display lit by the load itself would pass the replug check below without a replug.
            [ "$(drm_lines 'enabled ' | wc -l)" -eq "$on" ] ||
                die "c${i}: LATE_REPLUG needs the monitor unplugged before the load"
        else
            [ "$(drm_lines 'enabled ' | wc -l)" -eq $((on + 1)) ] ||
                die "c${i}: the console did not light the display"
        fi
        step "c${i}_show_tty" 10 sudo -n chvt 1
        # The console keeps what the last session left in its 80x25 buffer and
        # shows it in a corner of the new 240x75 screen; start from a clear one.
        sudo -n sh -c 'printf "\033[2J\033[H" >/dev/tty1'
        if [ -z "${QUIET:-}" ]; then
            : >"$SCROLLING"
            scroll_console "$i" &
            writer=$!
        fi
    fi
    step "c${i}_uvm_node" 10 sudo -n ln -sf /dev/nvidia-rs-uvm /dev/nvidia-uvm
    step "c${i}_nvidia_smi" 30 env LD_LIBRARY_PATH="$LIB" "$SMI"
    step "c${i}_cuda_probe_1" 60 env LD_LIBRARY_PATH="$LIB" python3 "$ROOT/tools/kepler_cuda_probe.py"
    step "c${i}_cuda_probe_2" 60 env LD_LIBRARY_PATH="$LIB" python3 "$ROOT/tools/kepler_cuda_probe.py"
    step "c${i}_device_query" 60 env LD_LIBRARY_PATH="$LIB" python3 "$ROOT/tools/kepler_device_query.py"
    step "c${i}_bandwidth" 90 env LD_LIBRARY_PATH="$LIB" python3 "$ROOT/tools/kepler_bandwidth.py"
    step "c${i}_vecadd" 60 env LD_LIBRARY_PATH="$LIB" KEPLER_BDF="$BDF" python3 "$ROOT/tools/kepler_vecadd.py"
    if [ -n "${LATE_REPLUG:-}" ]; then
        # The monitor was unplugged before the load: keep compute busy until it is
        # plugged back in (the poll lights it, up to COMPUTE_SECS), then once more.
        n=0
        t0=$SECONDS
        while [ "$(drm_lines 'enabled ' | wc -l)" -le "$on" ] && [ $((SECONDS - t0)) -lt "${COMPUTE_SECS:-150}" ]; do
            n=$((n + 1))
            step "c${i}_bandwidth_wait_$n" 90 env LD_LIBRARY_PATH="$LIB" python3 "$ROOT/tools/kepler_bandwidth.py"
        done
        [ "$(drm_lines 'enabled ' | wc -l)" -gt "$on" ] || die "c${i}: no monitor came back"
        step "c${i}_bandwidth_lit" 90 env LD_LIBRARY_PATH="$LIB" python3 "$ROOT/tools/kepler_bandwidth.py"
    fi
    if [ -n "${DEMO_SUITE:-}" ]; then
        # Its vectorAdd has no sm_30 kernel image and fails on stock R470 too.
        # Link speed while the samples run; drivers may change it with load.
        while sleep 0.2; do sudo -n lspci -vv -s "$BDF" | grep LnkSta:; done >"$LOG/c${i}_linksta.log" &
        sampler=$!
        for t in deviceQuery bandwidthTest; do
            step "c${i}_demo_$t" 120 env -C "$DEMO_SUITE" LD_LIBRARY_PATH="$LIB" "$DEMO_SUITE/$t"
        done
        kill "$sampler"
    fi
    if [ -n "${KEEP_DISPLAY:-}" ]; then
        if [ -z "${QUIET:-}" ]; then
            # Keep drawing a while after the last compute program: the copy path
            # may change back once compute lets go of BAR1.
            sleep 3
            kill -0 "$writer" 2>/dev/null || die "c${i}: the console writer had stopped"
            rm -f "$SCROLLING"
            wait "$writer"
        fi
        [ -z "$(drm_lines 'copy to the screen failed')" ] || die "c${i}: a copy to the screen failed"
        drm_lines 'screen copies now go through' | tee -a "$LOG/steps.log"
        show_ruler "c${i}_ruler"
        [ "$(drm_lines 'disabled ' | wc -l)" -eq "$off" ] || die "c${i}: the display went off during compute"
        step "c${i}_remove_picture" 60 sudo -n rmmod nvidia_rs_kepler_drm
        [ "$(drm_lines 'disabled (0)' | wc -l)" -gt "$off" ] || die "c${i}: not disabled cleanly"
    fi
    step "c${i}_unbind_nvidia_rs" 60 sudo -n sh -c "echo $BDF > /sys/bus/pci/drivers/nvidia_rs/unbind"
    step "c${i}_remove_nvidia_rs" 60 sudo -n rmmod nvidia_rs
    sudo -n rm -f /dev/nvidia-uvm
    echo "cycle $i mem_available_kb=$(awk '/MemAvailable/ {print $2}' /proc/meminfo)" \
        "slab_unreclaim_kb=$(awk '/SUnreclaim/ {print $2}' /proc/meminfo)" \
        "smi_err=$(grep -c 'ERR!' "$LOG/c${i}_nvidia_smi.log")" | tee -a "$LOG/cycles.log"
done
sudo -n dmesg > "$LOG/dmesg.txt"
echo "ALL PASS  logs: $LOG"
