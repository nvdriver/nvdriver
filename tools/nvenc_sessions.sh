#!/bin/bash
# How many h264_nvenc encodes run at the same time: starts STREAMS identical 720p encodes in real time, so that all
# of them hold their session together, then decodes each output on the CPU and compares the frames.
#   bash tools/nvenc_sessions.sh STREAMS OUTDIR
# Prints one line, "nvenc: N of STREAMS simultaneous encodes complete, D distinct output(s)". Exit status: 0 when at
# least one stream completed and the outputs are identical, 124 or 137 on timeout, 1 otherwise.
set -u -o pipefail
streams=${1:?streams} out=${2:?output directory}
seconds=8 rate=30
mkdir -p "$out" || exit 1
pids=()
for i in $(seq "$streams"); do
    # Timestamp reported frames on a common monotonic clock, excluding startup and teardown.
    ( timeout --foreground -k 5 60 ffmpeg -nostdin -hide_banner -loglevel error -progress pipe:1 \
        -re -f lavfi -i "testsrc2=size=1280x720:rate=$rate" -t "$seconds" -c:v h264_nvenc -f h264 -y "$out/$i.h264" \
        2> "$out/$i.err" | python3 -c '
import sys, time
start = end = None
for line in sys.stdin:
    if line.startswith("frame=") and int(line.split("=")[1]) > 0:
        end = time.monotonic_ns()
        if start is None:
            start = end
if start is None:
    sys.exit(1)
print(start, end)
' > "$out/$i.interval"
      status=("${PIPESTATUS[@]}")
      exit "$((status[0] ? status[0] : status[1]))"
    ) &
    pids+=($!)
done
timed_out=0
collect() {
    local rc
    wait "$1" && return 0
    rc=$?
    case "$rc" in 124|137) timed_out=$rc ;; esac
    return 1
}
ok=()
for i in $(seq "$streams"); do
    collect "${pids[$((i - 1))]}" && ok+=("$i")
done
decode() { # decode STREAM: the MD5 of its decoded frames, when the decoder succeeded and all of them are there
    timeout --foreground -k 5 60 ffmpeg -nostdin -hide_banner -loglevel error -i "$out/$1.h264" -f framemd5 - 2>> "$out/$1.err" \
        | grep -v '^#' > "$out/$1.frames" || {
        local rc=${PIPESTATUS[0]}
        return "$((rc ? rc : 1))"
    }
    [ "$(wc -l < "$out/$1.frames")" -eq $((seconds * rate)) ] && md5sum < "$out/$1.frames"
}
pids=()
for i in "${ok[@]}"; do
    decode "$i" > "$out/$i.md5" &
    pids+=($!)
done
digests=()
for i in "${!ok[@]}"; do
    collect "${pids[i]}" && digests+=("$out/${ok[i]}.md5")
done
# Count the peak among verified streams. At a tie, process endings before starts.
complete=$(python3 - "${digests[@]}" <<'PY'
import sys
events = []
for digest in sys.argv[1:]:
    with open(digest[:-4] + ".interval") as interval:
        start, end = map(int, interval.read().split())
    if start < end:
        events.extend([(start, 1), (end, -1)])
peak = active = 0
for _, change in sorted(events):
    active += change
    peak = max(peak, active)
print(peak)
PY
) || exit 1
distinct=$(sort -u -- "${digests[@]}" </dev/null | grep -c .)
echo "nvenc: $complete of $streams simultaneous encodes complete, $distinct distinct output(s)"
[ "$timed_out" -eq 0 ] || exit "$timed_out"
[ "$complete" -gt 0 ] && [ "$distinct" -eq 1 ]
