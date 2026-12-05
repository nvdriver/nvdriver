#!/bin/sh
# Health gate for the reboot-free dev loop.
#
#   sh tools/dev_health.sh [pre|pre-unbind BDF|post]
#
# pre  (default): safe to touch the GPU/module? No GPU node is opened.
# pre-unbind: check that NVML can still query the selected bound GPU.
# post: the freshly loaded module answers (opens a node, so it runs under a timeout).
# NV_RS_CUDA_LIBDIR selects isolated libraries and their paired nvidia-smi.
# Exit 0 = healthy, 1 = stop all GPU work and report to the user, 2 = usage.
set -u
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
MODE=${1:-pre}
case "$MODE:$#" in
    pre:0|pre:1|post:1) ;;
    pre-unbind:2) ;;
    *) echo "usage: $0 [pre|pre-unbind BDF|post]" >&2; exit 2 ;;
esac
BAD=0
fail() { echo "FAIL: $*"; BAD=1; }
warn() { echo "warn: $*"; }

TAINT=$(cat /proc/sys/kernel/tainted 2>/dev/null || true)
case "$TAINT" in
    ''|*[!0-9]*) fail "cannot read numeric /proc/sys/kernel/tainted (got '$TAINT')" ;;
    *)
        [ $((TAINT & 128)) -eq 0 ] || fail "kernel has oopsed (taint $TAINT); reboot is the only clean recovery"
        [ $((TAINT & 32)) -eq 0 ] || warn "bad page taint (taint $TAINT)"
        ;;
esac

# nvidia_rs_rt* parks in D state by design; any other D-state nvidia thread is a hang.
STUCK=$(ps -eLo pid=,stat=,comm= | awk '$2 ~ /^D/ && $3 ~ /nv_open_q|nvidia|nv_queue|rmmod|insmod/ && $3 !~ /^nvidia_rs_rt/')
[ -z "$STUCK" ] || fail "stuck nvidia tasks:
$STUCK"

# The kernel can be unloading the module from a task with any name.
if [ -e /sys/module/nvidia_rs/initstate ]; then
    if ! INITSTATE=$(cat /sys/module/nvidia_rs/initstate) || [ "$INITSTATE" != live ]; then
        fail "nvidia_rs is not live (kernel module state: ${INITSTATE:-unavailable})"
    fi
fi

# /sys/module/nvidia is nvidia_rs's own marker module; stock shows up as a PCI driver.
if [ -d /sys/bus/pci/drivers/nvidia ]; then
    fail "stock nvidia driver is registered; do not mix it with nvidia_rs"
fi

sudo -n true 2>/dev/null || fail "passwordless sudo is not available"

if [ -f "$ROOT/tools/dev_mode.sh" ] && ! sh "$ROOT/tools/dev_mode.sh" status 2>/dev/null | grep -q ': on'; then
    warn "dev mode is off: desktop processes can pin the module (sh tools/dev_mode.sh on)"
fi

SMI_BIN=nvidia-smi
SMI_LIBDIR=${NV_RS_CUDA_LIBDIR:-}
if [ "$MODE" != pre ] && [ "$BAD" -eq 0 ] && [ -n "$SMI_LIBDIR" ]; then
    case "$SMI_LIBDIR" in /*) ;; *) SMI_LIBDIR="$(pwd)/$SMI_LIBDIR" ;; esac
    if ! SMI_LIBDIR=$(CDPATH= cd "$SMI_LIBDIR" && pwd -P); then
        fail "cannot read NV_RS_CUDA_LIBDIR: $NV_RS_CUDA_LIBDIR"
    else
        SMI_BIN=$SMI_LIBDIR/nvidia-smi
        if [ ! -f "$SMI_BIN" ] || [ ! -x "$SMI_BIN" ]; then
            fail "isolated userspace needs its paired executable $SMI_BIN"
        else
            echo "health userspace: libraries=$SMI_LIBDIR; nvidia-smi=$SMI_BIN"
        fi
    fi
fi

if [ "$MODE" = pre-unbind ]; then
    [ "$BAD" -eq 0 ] || exit 1
    BDF=$2
    case "$BDF" in
        ""|*[!0-9a-f:.]*) echo "refusing: invalid PCI BDF" >&2; exit 2 ;;
    esac
    if ! printf '%s\n' "$BDF" | grep -qxE '[0-9a-f]{4,8}:[0-9a-f]{2}:[01][0-9a-f]\.[0-7]'; then
        echo "refusing: invalid PCI BDF" >&2
        exit 2
    fi
    if [ ! -e "/sys/bus/pci/drivers/nvidia_rs/$BDF" ]; then
        echo "FAIL: $BDF is no longer bound to nvidia_rs" >&2
        exit 1
    fi
    SMI=$(mktemp) || exit 1
    trap 'rm -f "$SMI"' EXIT
    # A stuck process can retain an output pipe after timeout has exited.
    set -- env LC_ALL=C
    [ -z "$SMI_LIBDIR" ] || set -- "$@" "LD_LIBRARY_PATH=$SMI_LIBDIR"
    timeout -k 5 15 sudo -n "$@" "$SMI_BIN" -i "$BDF" \
        --query-gpu=pci.bus_id,uuid --format=csv,noheader >"$SMI"
    status=$?
    if [ "$status" -ne 0 ]; then
        echo "FAIL: NVML query for $BDF exited $status; leaving GPU bound. Do not retry after a timeout." >&2
        exit "$status"
    fi
    if ! awk -F ',[[:space:]]*' -v expected="$BDF" '
        function pci_id(value) {
            value = tolower(value)
            sub(/^0+/, "", value)
            return value
        }
        NF == 2 && pci_id($1) == pci_id(expected) &&
            $2 ~ /^GPU-[[:xdigit:]-]+$/ && length($2) == 40 { matched++ }
        END { exit !(NR == 1 && matched == 1) }
    ' "$SMI"; then
        fail "NVML did not return a GPU UUID for $BDF; leaving GPU bound"
    fi
fi

if [ "$MODE" = post ]; then
    # A failed safety check above must not be followed by another GPU open.
    [ "$BAD" -eq 0 ] || { echo "health ($MODE): FAILED before the probe; no node was opened"; exit 1; }
    [ -e /sys/module/nvidia_rs ] || fail "nvidia_rs is not loaded"
fi
if [ "$MODE" = post ] && [ "$BAD" -eq 0 ]; then
    # The sampled probe is the only step that opens a node; a timeout is a stop signal.
    SMI=$(mktemp) || exit 1
    trap 'rm -f "$SMI"' EXIT
    set -- "$SMI_BIN" -L
    [ -z "$SMI_LIBDIR" ] || set -- env "LD_LIBRARY_PATH=$SMI_LIBDIR" "$@"
    if ! timeout -k 5 30 sudo -n "$@" >"$SMI" 2>&1; then
        fail "nvidia-smi -L failed or timed out (30 s); GSP-RM may be wedged. Do not retry:"
        cat "$SMI"
    else
        cat "$SMI"
        grep -q '^GPU 0:' "$SMI" || fail "nvidia-smi lists no GPU; runtime init failed (journalctl -k; if -12/ENOMEM: sync; echo 3 > /proc/sys/vm/drop_caches; echo 1 > /proc/sys/vm/compact_memory, then reload)"
        sudo -n dmesg --level=err,crit,alert,emerg 2>/dev/null | tail -5 | grep -i nvidia_rs && warn "nvidia_rs logged errors above"
    fi
fi

[ "$BAD" -eq 0 ] && echo "health ($MODE): ok"
exit "$BAD"
