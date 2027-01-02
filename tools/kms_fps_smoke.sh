#!/bin/sh
# Frame-rate smoke test for the display + GPU fence path: kmscube in atomic mode (GBM/EGL render,
# explicit fences, page flips) for a fixed number of frames, failing below a minimum fps.
# A fence that only completes through its timeout (NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS, 5 s) shows
# up here as ~0.2 fps while a single still frame still looks fine.
#
# Needs the display to itself (no compositor holding DRM master: stop sddm first) and a GL
# userspace that matches the loaded driver. Every open of the GPU runs under a timeout.
#
# kmscube renders through a GBM surface with the modifier given here. Without one, NVIDIA GBM places
# the linear surfaces in PCI memory, which display cannot scan out: the commit fails with EINVAL on
# stock 620 as well (SD-1964d in the scanout-surfaces PR). The default is the NVIDIA block-linear
# modifier KWin uses on Turing; pass "none" to test the linear path.
#
# Usage: sh tools/kms_fps_smoke.sh [device] [frames] [min_fps] [modifier|none]
# frames and min_fps are whole numbers from 1 to 999999999.
# Exit: 0 pass, 1 too slow, kmscube failed, or the run was interrupted, 2 timed out (treat as a stop signal,
# AGENTS.md §2).
set -u
DEV=${1:-/dev/dri/card0}
FRAMES=${2:-300}
MIN_FPS=${3:-30}
MODIFIER=${4:-0x0300000000606014}
for n in "$FRAMES" "$MIN_FPS"; do
    case $n in '' | 0* | *[!0-9]* | ??????????*) echo "FAIL: frames and min_fps must be whole numbers from 1 to 999999999, not '$n'"; exit 1 ;; esac
done
# Even at MIN_FPS the run fits with 10 s to spare for EGL start-up.
LIMIT=$((FRAMES / MIN_FPS + 10))
# After LIMIT, timeout sends SIGTERM; KILL_AFTER seconds later SIGKILL. Output goes to a file so a child that
# still holds a pipe cannot keep this script waiting after timeout has returned.
KILL_AFTER=5

command -v kmscube >/dev/null || { echo "FAIL: kmscube not installed"; exit 1; }
if [ "$MODIFIER" = none ]; then
    set -- -A -D "$DEV" -c "$FRAMES"
else
    set -- -A -D "$DEV" -c "$FRAMES" -m "$MODIFIER"
fi
TMP=$(mktemp -d "${TMPDIR:-/tmp}/kms-fps-smoke.XXXXXX") || exit 1
trap 'rm -rf "$TMP"' EXIT
OUT=$TMP/out
# kmscube stops at the first frame when poll() finds its stdin readable, which /dev/null and a closed pipe always are.
# A FIFO opened for reading and writing stays open and empty.
mkfifo "$TMP/stdin" || exit 1
rc=0
# In the background, so that a signal to this script ends the wait at once. timeout passes the SIGTERM on to kmscube and
# kills it after KILL_AFTER, so nothing holds the display when the script returns.
pid=
trap '[ -z "$pid" ] || { kill -TERM "$pid" 2>/dev/null; wait "$pid"; }; echo "FAIL: interrupted"; exit 1' HUP INT TERM
LC_ALL=C timeout -v -k "$KILL_AFTER" "$LIMIT" kmscube "$@" >"$OUT" 2>&1 0<>"$TMP/stdin" &
pid=$!
wait "$pid" || rc=$?
# 137 is also a kmscube that something else killed; timeout says (-v) whether the deadline had passed.
if [ "$rc" -eq 124 ] || { [ "$rc" -eq 137 ] && grep -q 'sending signal TERM' "$OUT"; }; then
    echo "FAIL: kmscube did not render $FRAMES frames within ${LIMIT}s (below $((FRAMES / LIMIT)) fps)"
    exit 2
fi
# kmscube prints "user interrupted!" and returns 0 when stdin has input; that is a partial run, not a pass.
if grep -q '^user interrupted!' "$OUT"; then
    echo "FAIL: kmscube stopped before $FRAMES frames (user input)"
    exit 1
fi
# kmscube reports "Rendered N frames in S sec (F fps)" when it stops after -c frames.
line=$(grep -E '^Rendered [0-9]+ frames' "$OUT" | tail -1)
if [ "$rc" -ne 0 ] || [ -z "$line" ]; then
    tail -15 "$OUT"
    echo "FAIL: kmscube exit $rc, no frame report"
    exit 1
fi
fps=$(printf '%s\n' "$line" | sed -nE 's/.*\(([0-9]+(\.[0-9]+)?) fps\).*/\1/p')
[ -n "$fps" ] || { echo "FAIL: no frame rate in: $line"; exit 1; }
if awk -v f="$fps" -v m="$MIN_FPS" 'BEGIN { exit !(f >= m) }'; then
    echo "PASS: $line (min $MIN_FPS fps)"
    exit 0
fi
echo "FAIL: $line (min $MIN_FPS fps)"
exit 1
