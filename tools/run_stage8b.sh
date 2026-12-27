#!/bin/sh
# Safe Stage 8B hardware runner for native-hello on Tesla V100 0000:b3:00.0 via nvidia_rs.
# Enforces AGENTS.md machine-safety gates:
#   1. Checks /proc/sys/kernel/tainted and no D-state nvidia/nv_open_q tasks before starting.
#   2. Runs pre-run stock CUDA baseline (timeout 20s).
#   3. Releases 0000:b3:00.0, loads nvidia_rs.ko (pci_target=0000:b3:00.0 runtime_engines=1),
#      binds 0000:b3:00.0, and executes native-hello in a private mount namespace.
#   4. Unbinds 0000:b3:00.0 before rmmod nvidia_rs and captures dmesg.
#   5. Clean-unload safety gate: refuses to rebind stock nvidia if GR unload timed out
#      (bringup note 4752001a 00000065), preventing stock nv_queue D-state hangs.
#   6. Restores 0000:b3:00.0 to stock nvidia and runs post-run stock CUDA baseline.
set -eu

# nvdriver registers its PCI driver as "nvidia" when that bus name is free and
# as "nvidia_rs" otherwise. A directory is nvdriver's only when its "module"
# link names nvidia_rs; a coexisting stock nvidia GPU keeps its own directory.
pci_driver_dir() {
    for d in /sys/bus/pci/drivers/nvidia_rs /sys/bus/pci/drivers/nvidia; do
        [ -d "$d" ] || continue
        m=$(readlink "$d/module" 2>/dev/null) || continue
        case "$m" in
            */module/nvidia_rs) printf '%s\n' "$d"; return 0 ;;
        esac
    done
    return 1
}

BDF="${BDF:-0000:b3:00.0}"
OUT_DIR="${OUT_DIR:-target/stage8b}"
TAG="${1:-latest}"
SEED="${SEED:-317866785}"

mkdir -p "$OUT_DIR"
DMESG_OUT="$OUT_DIR/stage8b-${TAG}.dmesg"
STRACE_OUT="$OUT_DIR/stage8b-${TAG}.strace"

echo "=== HEALTH CHECK ==="
TAINT_BEFORE=$(cat /proc/sys/kernel/tainted)
echo "tainted=$TAINT_BEFORE"
if ps -eLo stat,comm | grep -qE '^D.*(nv_open_q|nvidia)'; then
    echo "ABORT: D-state nvidia/nv_open_q task detected; refusing to touch GPUs."
    exit 1
fi
echo "NO_D_STATE"

echo "=== PRE-RUN STOCK BASELINE ==="
timeout 20 target/hardware-hello/native-hello target/hardware-hello/native_hello.sm70.cubin "$BDF" "$SEED"

echo "=== STAGE 8B ($TAG) ==="
# Without a reliable cutoff an earlier run's note could authorize this restore.
unset log
log=$(sudo dmesg)
DMESG_START_TS=$(printf '%s\n' "$log" | awk 'END {
    if (!match($0, /^\[[ ]*[0-9]+\.[0-9]+\]/)) exit 1
    print substr($0, 2, RLENGTH - 2)
}') || { echo "ABORT: cannot establish kernel log start time"; exit 1; }
unset log
sudo python3 tools/gpu_binding.py release "$BDF" >/dev/null
INSMOD_DONE=0
teardown_nvidia_rs() {
    rc=0
    if drv=$(pci_driver_dir) && [ -e "$drv/$BDF" ]; then
        if ! echo "$BDF" | sudo tee "$drv/unbind" >/dev/null; then
            rc=1
        fi
    fi
    if [ -e "/sys/bus/pci/devices/$BDF/driver_override" ]; then
        if ! echo "" | sudo tee "/sys/bus/pci/devices/$BDF/driver_override" >/dev/null; then
            rc=1
        fi
    fi
    if [ "$INSMOD_DONE" -eq 1 ] && [ -d /sys/module/nvidia_rs ]; then
        if ! sudo rmmod nvidia_rs; then
            rc=1
        fi
    fi
    if { drv=$(pci_driver_dir) && [ -e "$drv/$BDF" ]; } || [ -d /sys/module/nvidia_rs ]; then
        rc=1
    fi
    return "$rc"
}
cleanup_nvidia_rs() {
    teardown_nvidia_rs || true
}
trap cleanup_nvidia_rs EXIT
sudo insmod kernel-open/nvidia_rs.ko "pci_target=$BDF" runtime_engines=1
INSMOD_DONE=1
drv=$(pci_driver_dir) || {
    echo "ERROR: nvidia_rs's PCI driver directory is not registered"
    exit 2
}
DRIVER_NAME=${drv##*/}
if [ ! -e "/sys/bus/pci/devices/$BDF/driver" ]; then
    echo "$DRIVER_NAME" | sudo tee "/sys/bus/pci/devices/$BDF/driver_override" >/dev/null
    echo "$BDF" | sudo tee "$drv/bind" >/dev/null
fi

set +e
sudo timeout -k 5 30 python3 tools/rmapi_namespace_launcher.py \
    --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 \
    --bdf "0=$BDF" \
    --strace-out "$STRACE_OUT" \
    -- target/hardware-hello/native-hello target/hardware-hello/native_hello.sm70.cubin "$BDF" "$SEED"
HELLO_RC=$?
echo "HELLO_RC=$HELLO_RC"
teardown_nvidia_rs
TEARDOWN_RC=$?
set -e
if [ "$TEARDOWN_RC" -ne 0 ]; then
    echo "ERROR: nvidia_rs teardown failed; $BDF may remain bound. Check the device and module state."
    exit 2
fi
trap - EXIT

log=$(sudo dmesg)
printf '%s\n' "$log" | awk -v ts="$DMESG_START_TS" -v gpu="$BDF" '
    match($0, /^\[[ ]*[0-9]+\.[0-9]+\]/) && substr($0, 2, RLENGTH - 2) + 0 > ts + 0 &&
        (/nvidia_rs/ || index($0, gpu))' > "$DMESG_OUT"
unset log

echo "=== KEY DMESG LINES ($DMESG_OUT) ==="
grep -E '474f000|rt |504d0070|4752001a|504d0071|504d0072|41430040|41430041' "$DMESG_OUT" || true

# Require the driver's own message and reject contradictory unload results.
# dev_info prefixes the line with the bound PCI driver's name ("nvidia" or "nvidia_rs").
if ! awk -v gpu="$BDF" -v driver="$DRIVER_NAME" '
    BEGIN { prefix = driver " " gpu ": bringup note 4752001a " }
    { sub(/^\[[ ]*[0-9]+\.[0-9]+\] /, "") }
    index($0, prefix) == 1 { seen = 1; if ($0 != prefix "00000000") failed = 1 }
    END { exit !(seen && !failed) }' "$DMESG_OUT"; then
    echo "UNSAFE TO REBIND STOCK NVIDIA: clean GR unload (4752001a 00000000) of $BDF NOT observed!"
    echo "Leaving $BDF unbound. Do NOT open /dev/nvidia* on this GPU until root-caused."
    exit 2
fi

echo "=== REBIND STOCK NVIDIA & POST-RUN BASELINE ==="
sudo python3 tools/gpu_binding.py restore "$BDF" >/dev/null
timeout 20 target/hardware-hello/native-hello target/hardware-hello/native_hello.sm70.cubin "$BDF" "$SEED"
TAINT_AFTER=$(cat /proc/sys/kernel/tainted)
echo "tainted=$TAINT_AFTER"
if ps -eLo stat,comm | grep -qE '^D.*(nv_open_q|nvidia)'; then
    echo "WARNING: D-state nvidia/nv_open_q task detected after restore!"
    exit 3
fi
echo "NO_D_STATE"
exit "$HELLO_RC"
