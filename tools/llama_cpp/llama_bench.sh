#!/usr/bin/env bash
# Run llama-bench in the llama.cpp CUDA container with a bounded timeout.
#
# usage: llama_bench.sh <name> <host_gpu_list> <timeout_s> -- <llama-bench args...>
#   <host_gpu_list> is comma-separated host GPU indices, e.g. 0,1,2,3,4,5.
#   Only the listed /dev/nvidiaN and /dev/nvidia-rs-rmapi-gpuN nodes are exposed.
#
# Environment overrides:
#   MODEL_DIR=/models
#   CUDA_CACHE_DIR=$HOME/.cache/llama-cuda
#   HOST_CUDA_LIB=/usr/lib/x86_64-linux-gnu
#   LLAMA_IMAGE=ghcr.io/ggml-org/llama.cpp:full-cuda
#   LLAMA_DISABLE_FUSION=1        set GGML_CUDA_DISABLE_FUSION=1 (baseline)
#   LLAMA_ENABLE_P2P=1            set GGML_CUDA_P2P=1 (diagnostic; slower here)
#   LLAMA_DISABLE_GRAPHS=1        set GGML_CUDA_DISABLE_GRAPHS=1
#   CUDA_SCALE_LAUNCH_QUEUES=4x   optional CUDA launch queue scaling
#   GGML_CUDA_ALLREDUCE=internal  optional tensor-split allreduce selection
#
# Defaults match the verified Gen 697 inference config: fusion ON, PDL=0,
# P2P off, reference libcuda served from HOST_CUDA_LIB.

set -u

if [ "$#" -lt 3 ]; then
  echo "usage: $0 <name> <host_gpu_list> <timeout_s> [-- <llama-bench args...>]" >&2
  exit 2
fi

name=$1
devs=$2
tsec=$3
shift 3
[ "${1:-}" = "--" ] && shift

IFS=, read -ra arr <<< "$devs"
if [ "${#arr[@]}" -eq 0 ]; then
  echo "empty GPU list" >&2
  exit 2
fi

devargs=()
for d in "${arr[@]}"; do
  devargs+=(--device "/dev/nvidia$d" --device "/dev/nvidia-rs-rmapi-gpu$d")
done

# Podman exposes only the selected devices, so container ordinals are 0..N-1.
vis=$(seq -s, 0 $(( ${#arr[@]} - 1 )))

MODEL_DIR=${MODEL_DIR:-/models}
CUDA_CACHE_DIR=${CUDA_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/llama-cuda}
HOST_CUDA_LIB=${HOST_CUDA_LIB:-/usr/lib/x86_64-linux-gnu}
LLAMA_IMAGE=${LLAMA_IMAGE:-ghcr.io/ggml-org/llama.cpp:full-cuda}
mkdir -p "$CUDA_CACHE_DIR"

envargs=(
  -e "LD_LIBRARY_PATH=/host-cuda:/app"
  -e "CUDA_VISIBLE_DEVICES=$vis"
  -e "CUDA_DEVICE_ORDER=PCI_BUS_ID"
  -e "CUDA_CACHE_PATH=/cache"
  -e "GGML_CUDA_PDL=0"
)
if [ "${LLAMA_DISABLE_FUSION:-0}" = "1" ]; then
  envargs+=(-e "GGML_CUDA_DISABLE_FUSION=1")
fi
if [ "${LLAMA_ENABLE_P2P:-0}" = "1" ]; then
  envargs+=(-e "GGML_CUDA_P2P=1")
fi
if [ "${LLAMA_DISABLE_GRAPHS:-0}" = "1" ]; then
  envargs+=(-e "GGML_CUDA_DISABLE_GRAPHS=1")
fi
if [ -n "${CUDA_SCALE_LAUNCH_QUEUES:-}" ]; then
  envargs+=(-e "CUDA_SCALE_LAUNCH_QUEUES=$CUDA_SCALE_LAUNCH_QUEUES")
fi
if [ -n "${GGML_CUDA_ALLREDUCE:-}" ]; then
  envargs+=(-e "GGML_CUDA_ALLREDUCE=$GGML_CUDA_ALLREDUCE")
fi

cleanup() {
  timeout 5 podman kill "$name" >/dev/null 2>&1 || true
  timeout 8 podman rm -f "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

date -u +"start %H:%M:%S"
timeout -k 5 "$tsec" podman run --rm --name "$name" --entrypoint /app/llama-bench \
  --device /dev/nvidiactl --device /dev/nvidia-uvm \
  --device /dev/nvidia-rs-rmapi-ctl --device /dev/nvidia-rs-uvm \
  "${devargs[@]}" \
  -v /proc/driver/nvidia:/proc/driver/nvidia:ro -v /dev/char:/dev/char:ro \
  -v "$HOST_CUDA_LIB:/host-cuda:ro" -v "$MODEL_DIR:/models:ro" -v "$CUDA_CACHE_DIR:/cache" \
  "${envargs[@]}" \
  "$LLAMA_IMAGE" "$@"
rc=$?
cleanup
date -u +"end %H:%M:%S"
echo "bench_rc=$rc"
exit $rc
