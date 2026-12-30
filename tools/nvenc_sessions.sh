#!/bin/bash
# How many h264_nvenc encodes run at the same time: starts STREAMS identical 720p encodes in real time, so that all
# of them hold their session together, then decodes each output on the CPU and compares the frames.
#   bash tools/nvenc_sessions.sh STREAMS OUTDIR
# Prints one line, "nvenc: N of STREAMS simultaneous encodes complete, D distinct output(s)". Exit status: 0 when at
# least one stream completed and the outputs are identical, 1 otherwise.
set -u -o pipefail
streams=${1:?streams} out=${2:?output directory}
seconds=8 rate=30
mkdir -p "$out" || exit 1
pids=()
for i in $(seq "$streams"); do
    timeout 60 ffmpeg -nostdin -hide_banner -loglevel error -re -f lavfi -i "testsrc2=size=1280x720:rate=$rate" \
        -t "$seconds" -c:v h264_nvenc -f h264 -y "$out/$i.h264" 2> "$out/$i.err" &
    pids+=($!)
done
ok=()
for i in $(seq "$streams"); do
    wait "${pids[$((i - 1))]}" && ok+=("$i")
done
decode() { # decode STREAM: the MD5 of its decoded frames, when the decoder succeeded and all of them are there
    timeout 60 ffmpeg -nostdin -hide_banner -loglevel error -i "$out/$1.h264" -f framemd5 - 2>> "$out/$1.err" \
        | grep -v '^#' > "$out/$1.frames" || return 1
    [ "$(wc -l < "$out/$1.frames")" -eq $((seconds * rate)) ] && md5sum < "$out/$1.frames"
}
for i in "${ok[@]}"; do decode "$i" > "$out/$i.md5" & done
wait
complete=0
for i in "${ok[@]}"; do [ -s "$out/$i.md5" ] && complete=$((complete + 1)); done
distinct=$(cat "$out"/*.md5 2>/dev/null | sort -u | grep -c .)
echo "nvenc: $complete of $streams simultaneous encodes complete, $distinct distinct output(s)"
[ "$complete" -gt 0 ] && [ "$distinct" -eq 1 ]
