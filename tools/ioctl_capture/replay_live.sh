#!/bin/sh
# Replays the recorded stock workloads against the loaded nvidia_rs and diffs the ioctl
# transcript with the stock golden (captures/golden/stock-620.73.04.json).
#
#   sh tools/ioctl_capture/replay_live.sh            # fail on a divergence not in captures/baseline/
#   sh tools/ioctl_capture/replay_live.sh --update   # accept the current divergences as the baseline
#
# Needs nvidia_rs loaded and healthy (tools/dev_health.sh). It only opens the driver's nodes
# like any CUDA program; it never swaps drivers.
set -u
usage() {
    cat <<'EOF'
usage: replay_live.sh [--update]
       replay_live.sh -h | --help

Replay nvidia-smi -L, nvidia-smi and cuda-basic against the loaded driver.
By default, compare with the stock capture and fail on new divergences.
--update  Replace each replayed workload's baseline with its current divergences.
EOF
}

UPDATE=
[ "$#" -le 1 ] || { usage >&2; exit 2; }
if [ "$#" -eq 1 ]; then
    case "$1" in
        --update) UPDATE=--update-baseline ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
fi
cd "$(dirname "$0")/../.." || exit 2
GOLDEN=captures/golden/stock-620.73.04.json
[ -f "$GOLDEN" ] || { echo "missing golden capture: $GOLDEN" >&2; exit 2; }
[ ! -f tools/dev_health.sh ] || sh tools/dev_health.sh pre >/dev/null 2>&1 || { echo "dev_health pre failed; not replaying"; exit 1; }
[ -d /sys/module/nvidia_rs ] || { echo "nvidia_rs is not loaded"; exit 1; }
mkdir -p captures/ours captures/baseline
workloads='nvidia-smi-L nvidia-smi cuda-basic'
for name in $workloads; do
    case "$name" in
        nvidia-smi-L) set -- nvidia-smi -L ;;
        nvidia-smi) set -- nvidia-smi ;;
        cuda-basic) set -- python3 tools/ioctl_capture/cuda_basic.py ;;
    esac
    CAPTURE_SUDO=sudo NV_CAPTURE_ALLOW_WORKLOAD_FAIL=1 \
        sh tools/ioctl_capture/capture_stock.sh run "ours/$name" -- "$@" || exit $?
    [ -s "captures/ours/$name.jsonl" ] || {
        echo "empty capture for $name; refusing to diff or update baselines" >&2
        exit 1
    }
done

rc=0
for name in $workloads; do
    python3 tools/ioctl_capture/replay_diff.py diff "$GOLDEN" "$name" \
        "captures/ours/$name.jsonl" --baseline "captures/baseline/$name.json" $UPDATE || rc=1
done
exit $rc
