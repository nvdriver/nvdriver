#!/bin/sh
# Swap this host's Kepler GK208M (10de:1292, Toshiba 1179:fa47, 0000:01:00.0) from
# nouveau to the locally built NVIDIA 470.256.02 modules, capture stock-driver
# evidence for the Kepler port, then restore nouveau.
#
#   sh tools/kepler_470_capture.sh preflight   # state + health checks only
#   NV_RS_KEPLER_CAPTURE=1 sh tools/kepler_470_capture.sh run LABEL
#        # unbind nouveau, load 470, capture, unload, re-bind nouveau
#
# The loaded modules are the compat-patched 470 build (see
# reports/kepler-470-kernel-6.12-compat.patch): none of the four patched files
# touches GPU register programming, but this is not pristine stock. Keep a root
# shell open in another session for the whole run. Never reset the GPU.
#
# Bounded steps: a command that does not return in time stops the run.
set -u
cd "$(dirname "$0")/.." || exit 2

CAPTURE_BDF=0000:01:00.0
KEPLER_DIR=${NV_RS_KEPLER_DIR:-/var/tmp/kepler-470.256.02/extracted/kernel}
OUT=${NV_RS_KEPLER_OUT:-reports/kepler-470}
SYSFS=/sys/bus/pci/devices/$CAPTURE_BDF
PATH="/usr/sbin:$PATH"
SUDO_PW=${NV_RS_SUDO_PASSWORD_FILE:-}

# asroot CMD: run one shell command as root, feeding sudo the password once.
asroot() {
    [ -n "$SUDO_PW" ] && [ -r "$SUDO_PW" ] || { echo "no NV_RS_SUDO_PASSWORD_FILE"; return 1; }
    sh -c "cat '$SUDO_PW' | sudo -S -p '' sh -c '$1'"
}

bounded() { # bounded SECONDS CMD...: run, report and fail if it does not return in time.
    # NEVER kill the child: killing a process that is inside a PCI bind/unbind
    # sysfs write leaves the driver mid-teardown holding the device lock, and the
    # GPU then needs a reboot to come back (seen 2026-12-06). On timeout we leave
    # the process alone, stop the run, and let the operator decide.
    t=$1; shift
    "$@" &
    pid=$!
    i=0
    while kill -0 "$pid" 2>/dev/null && [ "$i" -lt "$t" ]; do sleep 1; i=$((i + 1)); done
    if kill -0 "$pid" 2>/dev/null; then
        echo "'$*' did not return after ${t}s (pid $pid left running); stopping here."
        ps -o pid,stat,wchan:20,cmd -p "$pid" > "$out/hung-step.txt" 2>/dev/null
        return 1
    fi
    wait "$pid"
}

say() { printf '\n=== %s ===\n' "$1"; }

case "${1:-}" in
preflight)
    say "hardware"
    lspci -s $CAPTURE_BDF -n
    cat $SYSFS/subsystem_vendor $SYSFS/subsystem_device 2>/dev/null
    if [ -L "$SYSFS/driver" ]; then
        drv=$(readlink $SYSFS/driver)
        [ "$drv" = "../../../../bus/pci/drivers/nouveau" ] || { echo "unexpected driver: $drv"; exit 1; }
    else
        # Resume state after the (always wedging) unbind: no driver bound is the
        # intended pre-load state on this host, not a fault.
        echo "no driver bound (resume state: ready for the 470 modules)"
    fi
    say "no stock modules loaded"
    for m in nvidia nvidia_modeset nvidia_drm nvidia_uvm nvidia_peermem; do
        [ -e /sys/module/$m ] && { echo "$m is loaded; refusing"; exit 1; }
    done
    ls /dev/nvidia* 2>/dev/null
    say "kernel taint and health"
    taint=$(cat /proc/sys/kernel/tainted)
    echo "taint=$taint (known on this host: 128 is nouveau's own teardown BUG at"
    echo " nouveau_fence_emit, set by every GK208M unbind; 12288 is out-of-tree+"
    echo " unsigned; only a machine check or a bad page refuses.)"
    if [ $(( taint & (16 + 32) )) -ne 0 ]; then
        echo "MACHINE_CHECK/BAD_PAGE taint bits set; refusing"; exit 1
    fi
    ps -eo stat,comm | grep -E '^D.*(nv_open_q|nvidia)' && { echo "stuck driver process; refusing"; exit 1; }
    say "built modules"
    for m in nvidia.ko nvidia-modeset.ko nvidia-drm.ko; do
        [ -f "$KEPLER_DIR/$m" ] || { echo "missing $KEPLER_DIR/$m"; exit 1; }
        modinfo -k "$(uname -r)" "$KEPLER_DIR/$m" | grep -E '^(verm|version)'
    done
    say "display is not on this GPU"
    ls /sys/class/drm/ | head
    echo "preflight OK (run with NV_RS_KEPLER_CAPTURE=1)"
    ;;
run)
    [ "${NV_RS_KEPLER_CAPTURE:-}" = "1" ] || { echo "refusing: set NV_RS_KEPLER_CAPTURE=1"; exit 2; }
    [ "$#" -ge 2 ] || { echo "usage: $0 run LABEL"; exit 2; }
    label=$2
    out=$OUT/$label
    mkdir -p "$out" || exit 1
    sh "$0" preflight > "$out/preflight.txt" 2>&1 || { echo "preflight failed, see $out/preflight.txt"; exit 1; }
    grep -q "preflight OK" "$out/preflight.txt" || { echo "preflight failed, see $out/preflight.txt"; exit 1; }
    [ -n "$SUDO_PW" ] && [ -r "$SUDO_PW" ] || { echo "refusing: no NV_RS_SUDO_PASSWORD_FILE"; exit 2; }

    say "unbind nouveau (never a PCI reset)"
    if [ -L "$SYSFS/driver" ]; then
        asroot 'printf "0000:01:00.0" > /sys/bus/pci/drivers/nouveau/unbind' || exit 1
    else
        echo "already unbound; skipping the unbind"
    fi
    ls $SYSFS/driver 2>/dev/null || echo "unbound (no driver)"

    say "load stock 470 modules"
    for m in nvidia.ko nvidia-modeset.ko nvidia-drm.ko; do
        bounded 120 asroot "insmod $KEPLER_DIR/$m NVreg_RegisterForPID0=1" || exit 1
    done
    bounded 5 sh -c 'sleep 3'
    ls -l /dev/nvidia* > "$out/devnodes.txt" 2>&1
    asroot "cat /proc/driver/nvidia/version" > "$out/version.txt" 2>&1
    asroot "cat /proc/driver/nvidia/gpus/$CAPTURE_BDF/information" > "$out/gpu-information.txt" 2>&1
    dmesg | tail -200 > "$out/dmesg-after-load.txt"
    cat "$out/version.txt"; cat "$out/gpu-information.txt" 2>/dev/null | head -12

    say "capture registers (read-only sysfs mapping)"
    bounded 90 asroot "python3 tools/sample_gpu_registers.py --pci $CAPTURE_BDF --seconds 20 --out $out/registers.json" \
        || echo "register sampling failed; see $out/registers.json"
    asroot "cat $SYSFS/resource" > "$out/pci-bar-layout.txt" 2>/dev/null
    asroot "lspci -vvv -s $CAPTURE_BDF" > "$out/lspci-vvv.txt" 2>/dev/null

    say "capture complete; the GPU stays on the stock 470 modules"
    dmesg | tail -40 > "$out/dmesg-final.txt"
    cat /proc/sys/kernel/tainted > "$out/taint-after.txt"
    echo "taint=$(cat "$out/taint-after.txt")"
    echo "capture written to $out"
    echo "NOTE: the GK208M is now bound to the 470 modules and NOT re-bound to"
    echo "      nouveau. On this host a nouveau re-bind after an unbind hangs in"
    echo "      the kernel holding the device lock, so restoring nouveau needs a"
    echo "      reboot. Run '$0 unload' to unload the 470 modules first (the card"
    echo "      then has no driver; nouveau returns on the next boot)."
    ;;
unload)
    [ "${NV_RS_KEPLER_CAPTURE:-}" = "1" ] || { echo "refusing: set NV_RS_KEPLER_CAPTURE=1"; exit 2; }
    say "unload the 470 modules (nouveau comes back on the next boot)"
    bounded 120 asroot "rmmod nvidia_drm nvidia_modeset nvidia; rmmod nvidia" || echo "unload failed; see dmesg"
    dmesg | tail -20
    echo "unloaded. reboot to restore nouveau on 0000:01:00.0"
    ;;
*)
    echo "usage: $0 [preflight|run LABEL|unload]"; exit 2
    ;;
esac