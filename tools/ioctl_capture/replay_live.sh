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
cd "$(dirname "$0")/../.." || exit 2
UPDATE=
case "$#" in
0) ;;
1)
    if [ "$1" = "--update" ]; then
        UPDATE=--update-baseline
    else
        echo "usage: $0 [--update]" >&2
        exit 2
    fi
    ;;
*)
    echo "usage: $0 [--update]" >&2
    exit 2
    ;;
esac
GOLDEN=captures/golden/stock-620.73.04.json
[ -f "$GOLDEN" ] || { echo "missing golden capture: $GOLDEN" >&2; exit 2; }
[ ! -f tools/dev_health.sh ] || sh tools/dev_health.sh pre >/dev/null 2>&1 || { echo "dev_health pre failed; not replaying"; exit 1; }
[ -d /sys/module/nvidia_rs ] || { echo "nvidia_rs is not loaded"; exit 1; }
mkdir -p captures/ours captures/baseline || exit 2
run_dir=$(mktemp -d captures/ours/run.XXXXXXXX) || exit 2
echo "replay captures: $run_dir"
workloads='nvidia-smi-L nvidia-smi cuda-basic'
for name in $workloads; do
    case "$name" in
        nvidia-smi-L) set -- nvidia-smi -L ;;
        nvidia-smi) set -- nvidia-smi ;;
        cuda-basic) set -- python3 tools/ioctl_capture/cuda_basic.py ;;
    esac
    allow_failure=0
    if [ -z "$UPDATE" ] && [ "$name" != cuda-basic ]; then allow_failure=1; fi
    CAPTURE_SUDO=sudo NV_CAPTURE_ALLOW_WORKLOAD_FAIL=$allow_failure sh tools/ioctl_capture/capture_stock.sh run "${run_dir#captures/}/$name" -- "$@" || exit $?
done

rc=0
for name in $workloads; do
    python3 tools/ioctl_capture/replay_diff.py diff "$GOLDEN" "$name" \
        "$run_dir/$name.jsonl" --baseline "captures/baseline/$name.json" $UPDATE || rc=1
done
exit $rc
