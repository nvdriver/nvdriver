#!/bin/sh
# Swaps the laptop GPU to the stock NVIDIA open modules, records userspace ioctls, swaps back.
#
#   sh tools/ioctl_capture/capture_stock.sh swap      # unload nvidia_rs, load stock nvidia + nvidia-uvm
#   sh tools/ioctl_capture/capture_stock.sh run NAME -- CMD...   # record CMD into captures/NAME.jsonl
#   sh tools/ioctl_capture/capture_stock.sh restore   # unload stock, reload nvidia_rs via dev_reload.sh
#
# Needs the stock modules built for the running kernel (STOCK_SRC, default
# ../nvidia-open-620.73.04/kernel-open) and the user's explicit approval for the swap.
# Never reset the GPU or reboot from here. A command that times out is a stop signal.
set -u
cd "$(dirname "$0")/../.." || exit 2
STOCK_SRC=${STOCK_SRC:-$(pwd)/../nvidia-open-620.73.04/kernel-open}
mkdir -p captures || exit 2

bounded() { # bounded SECONDS CMD...: run, report and fail if it does not return in time
    t=$1; shift
    "$@" &
    pid=$!
    i=0
    while kill -0 "$pid" 2>/dev/null && [ "$i" -lt "$t" ]; do sleep 1; i=$((i + 1)); done
    if kill -0 "$pid" 2>/dev/null; then
        echo "'$*' did not return after ${t}s (pid $pid left running); stopping here."
        return 1
    fi
    wait "$pid"
}

publish_capture() (
    # Serialize publishers for this directory while retaining each previous file.
    exec 9<"${out%/*}" || exit 2
    flock -x 9 || exit 2
    previous="$build/previous"
    mkdir -- "$previous" || exit 2
    for part in stdout stderr jsonl; do
        target="$out.$part"
        if [ -e "$target" ] || [ -L "$target" ]; then
            if ! ln -P -- "$target" "$previous/$part"; then
                rm -f -- "$previous/stdout" "$previous/stderr" "$previous/jsonl"
                rmdir -- "$previous"
                exit 2
            fi
        fi
    done
    attempted=
    rollback() {
        trap '' HUP INT TERM
        rollback_failed=0
        for original in $attempted; do
            staged="$build/$original.snapshot"
            [ "$original" != jsonl ] || staged="$trace"
            [ ! -e "$staged" ] || continue
            backup="$previous/$original"
            if [ -e "$backup" ] || [ -L "$backup" ]; then
                mv -fT -- "$backup" "$out.$original" || rollback_failed=1
            else
                rm -f -- "$out.$original" || rollback_failed=1
            fi
        done
        if [ "$rollback_failed" -ne 0 ]; then
            echo "capture rollback failed. Recover previous files from $previous" >&2
            exit 2
        fi
        rm -f -- "$previous/stdout" "$previous/stderr" "$previous/jsonl"
        rmdir -- "$previous"
        exit 2
    }
    trap rollback HUP INT TERM
    for part in stdout stderr jsonl; do
        source="$build/$part.snapshot"
        [ "$part" != jsonl ] || source="$trace"
        attempted="$part $attempted"
        mv -fT -- "$source" "$out.$part" || rollback
    done
    trap - HUP INT TERM
    rm -f -- "$previous/stdout" "$previous/stderr" "$previous/jsonl"
    rmdir -- "$previous"
)
case "${1:-}" in
swap)
    [ "$#" -eq 1 ] || { echo "usage: $0 swap"; exit 2; }
    # Opt-in: the swap unbinds a GPU from nvidia_rs and loads the stock modules. Name the one device.
    CAPTURE_BDF=${NV_RS_CAPTURE_BDF:-}
    case "$CAPTURE_BDF" in
    [0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f].[0-7]) ;;
    *) echo "refusing: set NV_RS_CAPTURE_BDF=<domain:bus:dev.fn> (lowercase hex, the one GPU the swap may unbind)"; exit 2 ;;
    esac
    [ -d "/sys/bus/pci/devices/$CAPTURE_BDF" ] || { echo "refusing: PCI device $CAPTURE_BDF does not exist"; exit 2; }
    for d in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ -e "$d" ] || continue
        [ "${d##*/}" = "$CAPTURE_BDF" ] || { echo "refusing: nvidia_rs is also bound to ${d##*/}"; exit 2; }
    done
    [ ! -f tools/dev_health.sh ] || sh tools/dev_health.sh pre || exit 1
    for m in nvidia.ko nvidia-uvm.ko; do
        [ -f "$STOCK_SRC/$m" ] || { echo "missing $STOCK_SRC/$m"; exit 2; }
    done
    sudo systemctl stop nvidia-persistenced 2>/dev/null
    for d in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ -e "$d" ] || continue
        bounded 60 sh -c 'printf "%s\n" "$1" | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind >/dev/null' _ "${d##*/}" || exit 1
    done
    for m in nvidia_rs nvidia_uvm nvidia; do
        [ -e "/sys/module/$m" ] || continue
        bounded 90 sudo rmmod "$m" || exit 1
    done
    bounded 120 sudo insmod "$STOCK_SRC/nvidia.ko" || exit 1
    bounded 60 sudo insmod "$STOCK_SRC/nvidia-uvm.ko" || exit 1
    sleep 2
    ls -l /dev/nvidia* && cat /proc/driver/nvidia/version
    ;;
run)
    [ "$#" -ge 2 ] || { echo "usage: $0 run NAME -- CMD..."; exit 2; }
    name=$2; shift 2
    [ "${1:-}" = "--" ] && shift
    case "$name" in
        ''|/*|*/|*[!a-zA-Z0-9_./-]*) echo "invalid capture name: $name" >&2; exit 2 ;;
    esac
    case "/$name/" in
        *'/../'*|*'/./'*|*'//'*) echo "invalid capture name: $name" >&2; exit 2 ;;
    esac
    [ "$#" -gt 0 ] || { echo "missing capture command" >&2; exit 2; }
    duration=${NV_CAPTURE_TIMEOUT:-${CAPTURE_TIMEOUT:-20}}
    case "$duration" in
        ''|*[!0-9]*) echo "NV_CAPTURE_TIMEOUT must be a positive number of seconds" >&2; exit 2 ;;
    esac
    [ "$duration" -gt 0 ] || { echo "NV_CAPTURE_TIMEOUT must be positive" >&2; exit 2; }
    taint=$(cat /proc/sys/kernel/tainted) || exit 1
    if [ "$((taint & 128))" -ne 0 ]; then
        echo "refusing capture: the kernel has an oops taint ($taint)" >&2
        exit 1
    fi
    tasks=$(ps -eo stat=,comm=) || exit 1
    if ! printf '%s\n' "$tasks" | awk '$1 ~ /^D/ && $2 ~ /nv_open_q|nvidia/ {print; bad=1} END {exit bad}'; then
        echo "refusing capture: an NVIDIA task is in uninterruptible sleep" >&2
        exit 1
    fi
    [ ! -f tools/dev_health.sh ] || sh tools/dev_health.sh pre-capture || exit 1

    umask 077
    out=captures/$name
    mkdir -p -- "${out%/*}" || exit 2
    build=$(mktemp -d "${out%/*}/.capture.XXXXXXXX") || exit 2
    trap 'rm -f -- "$build/nv_ioctl_capture.so" "$build/trace.jsonl" "$build/writers" \
        "$build/stdout" "$build/stderr" "$build/status" \
        "$build/stdout.snapshot" "$build/stderr.snapshot" "$build/status.snapshot"; rmdir -- "$build"' EXIT
    trap 'exit 1' HUP INT TERM
    shim="$build/nv_ioctl_capture.so"
    if [ "${NV_CAPTURE_IO_URING:-0}" = 1 ]; then
        uring_flags=$(pkg-config --cflags --libs liburing) || exit 2
        # pkg-config emits separate compiler and linker arguments.
        # shellcheck disable=SC2086
        gcc -shared -fPIC -O2 -pthread -DNV_CAPTURE_IO_URING -o "$shim" \
            tools/ioctl_capture/nv_ioctl_capture.c $uring_flags -ldl || exit 2
    else
        gcc -shared -fPIC -O2 -pthread -o "$shim" tools/ioctl_capture/nv_ioctl_capture.c -ldl || exit 2
    fi

    trace="$build/trace.jsonl"
    : > "$trace" || exit 2
    : > "$build/status" || exit 2
    : > "$build/writers" || exit 2
    started=$(awk '{print $1}' /proc/uptime) || exit 2
    # CAPTURE_SUDO=sudo is needed against nvidia_rs when dev mode makes the nodes root-only.
    # The workload and its descendants inherit the shared writer lock across exec.
    ${CAPTURE_SUDO:-} sh -c '
        exec 8<"$1" || exit 125
        flock -s 8 || exit 125
        shift
        exec "$@"
    ' capture "$build/writers" timeout -k 5 -- "$duration" env \
        NV_CAPTURE_OUT="$(pwd)/$trace" NV_CAPTURE_STATUS="$(pwd)/$build/status" \
        LD_PRELOAD="$(pwd)/$shim" "$@" \
        > "$build/stdout" 2> "$build/stderr"
    status=$?
    capture_remaining() {
        awk -v start="$started" -v limit="$duration" \
            '{left = start + limit - $1; printf "%.3f", (left > 0 ? left : 0)}' /proc/uptime
    }
    exec 8<"$build/writers" || exit 2
    exec 7<"$trace" || exit 2
    writers_done=1
    remaining=$(capture_remaining) || exit 2
    flock -x -w "$remaining" 8 || writers_done=0
    remaining=$(capture_remaining) || exit 2
    if [ "$writers_done" -eq 1 ]; then
        flock -x -w "$remaining" 7 || writers_done=0
    fi
    if [ "$writers_done" -eq 0 ]; then
        printf '%s\n' 'capture writer remained active at the deadline' >> "$build/status"
    fi
    records=0
    if [ "$writers_done" -eq 1 ]; then
        records=$(wc -l < "$trace") || exit 2
    fi
    # A descendant may still hold a log descriptor. Copy the observed length
    # into a new file so later writes cannot alter published diagnostics.
    for part in stdout stderr status; do
        bytes=$(stat -c %s -- "$build/$part") || exit 2
        head -c "$bytes" -- "$build/$part" > "$build/$part.snapshot" || exit 2
    done
    echo "exit=$status records=$records"
    result=$status
    case "$status" in
        124|125|126|127) ;;
        *)
            if [ "$status" -lt 128 ] && [ "${NV_CAPTURE_ALLOW_WORKLOAD_FAIL:-0}" = 1 ] && [ "$records" -gt 0 ]; then
                result=0
            fi
            ;;
    esac
    if [ "$result" -eq 0 ]; then
        grep -F -- 'NV_CAPTURE_ERROR:' "$build/stderr.snapshot" >/dev/null
        diagnostics=$?
        if [ "$records" -eq 0 ] || [ "$writers_done" -eq 0 ] || [ "$diagnostics" -ne 1 ] ||
            ! awk -v records="$records" '
                $0 == "NV_CAPTURE_BEGIN" { started++; next }
                $0 == "NV_CAPTURE_OK" { finished++; next }
                { bad = 1 }
                END { exit (bad || started != records || finished != records) }
            ' "$build/status.snapshot"; then
            result=1
        fi
    fi
    if [ "$result" -ne 0 ]; then
        failed=$(mktemp -d "$out.failed.XXXXXXXX") || exit 2
        mv -fT -- "$build/stdout.snapshot" "$failed/stdout" || exit 2
        mv -fT -- "$build/stderr.snapshot" "$failed/stderr" || exit 2
        mv -fT -- "$build/status.snapshot" "$failed/status" || exit 2
        echo "capture failed: $name (see logs and status in $failed)" >&2
        exit "$result"
    fi
    publish_capture || exit 2
    ;;
restore)
    [ "$#" -eq 1 ] || { echo "usage: $0 restore"; exit 2; }
    if [ -n "${NV_RS_CAPTURE_BDF:-}" ]; then
        case "$NV_RS_CAPTURE_BDF" in
        [0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f].[0-7]) ;;
        *) echo "refusing: invalid NV_RS_CAPTURE_BDF=$NV_RS_CAPTURE_BDF"; exit 2 ;;
        esac
    fi
    sync; sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches; echo 1 > /proc/sys/vm/compact_memory'
    for m in nvidia_uvm nvidia; do
        [ -e "/sys/module/$m" ] || continue
        bounded 120 sudo rmmod "$m" || exit 1
    done
    # nvidia-modprobe made real nodes (major != nvidia_rs's misc 10) that would shadow our symlinks.
    sudo rm -f /dev/nvidia-uvm /dev/nvidia-uvm-tools /dev/nvidiactl
    for n in /dev/nvidia[0-9]*; do
        [ -e "$n" ] || [ -L "$n" ] || continue
        sudo rm -f "$n"
    done
    # Reloading nvidia_rs needs tools/dev_reload.sh (development-mode tooling, separate PR).
    if [ -f tools/dev_reload.sh ]; then
        NV_RS_DEV_RELOAD_BDF=${NV_RS_CAPTURE_BDF:-} sh tools/dev_reload.sh || exit 1
    else
        echo "stock modules unloaded; load nvidia_rs yourself (tools/dev_reload.sh is not in this tree)"
    fi
    sudo udevadm trigger --action=add --subsystem-match=misc
    ;;
*)
    echo "usage: $0 swap | run NAME -- CMD... | restore"; exit 2 ;;
esac
