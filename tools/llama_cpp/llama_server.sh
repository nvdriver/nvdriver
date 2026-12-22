#!/usr/bin/env bash
# Serve a GGUF model with llama-server (OpenAI-compatible HTTP API) in the
# llama.cpp CUDA container using the same bounded device/mount
# setup as llama_bench.sh.
#
# Default = measured primary model: Muse Glimmer 1.5 30B UD-Q4_K_XL on two
# fast GPUs (host 0,1) with fusion disabled (fusion ON aborts on Pascal).
# Press Ctrl-C to stop; the cleanup trap stops/removes the container.
#
# Environment overrides:
#   LLAMA_MODEL=/models/hf-muse-glimmer-1.5-30b/Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf
#   LLAMA_GPUS=0,1              host GPU indices (container ordinals 0..N-1)
#   LLAMA_PORT=8080
#   LLAMA_HOST=127.0.0.1        publish address (use 0.0.0.0 for LAN access)
#   LLAMA_CTX=8192              context size (Muse 2-GPU headroom is modest)
#   LLAMA_BATCH=512             prompt batch (-b); default 2048 OOMs on Muse
#   LLAMA_UBATCH=128            ubatch (-ub); default 512 OOMs on Muse
#   LLAMA_THREADS=4
#   LLAMA_PARALLEL=1
#   LLAMA_ALIAS=<model basename>
#   LLAMA_DISABLE_FUSION=1      default 1 for Muse; set 0 for Bonsai/Ornith/Qwen
#   LLAMA_API_KEY=...           optional bearer auth
#   LLAMA_FA=on|off|auto        optional explicit flash-attention mode
#   MODEL_DIR=/models
#   CUDA_CACHE_DIR=$HOME/.cache/llama-cuda
#   HOST_CUDA_LIB=...           reference libcuda directory
#   LLAMA_IMAGE=ghcr.io/ggml-org/llama.cpp:full-cuda
#   LLAMA_SERVER_NAME=llama-server-<port>
#   LLAMA_SERVER_TIMEOUT=...    optional timeout(1) bound for experiments
#
# Extra args after this script are appended to llama-server.

set -u

MODEL_DIR=${MODEL_DIR:-/models}
CUDA_CACHE_DIR=${CUDA_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/llama-cuda}
HOST_CUDA_LIB=${HOST_CUDA_LIB:-/usr/lib/x86_64-linux-gnu}
LLAMA_IMAGE=${LLAMA_IMAGE:-ghcr.io/ggml-org/llama.cpp:full-cuda}
model=${LLAMA_MODEL:-/models/hf-muse-glimmer-1.5-30b/Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf}
gpus=${LLAMA_GPUS:-0,1}
port=${LLAMA_PORT:-8080}
bind=${LLAMA_HOST:-127.0.0.1}
ctx=${LLAMA_CTX:-8192}
batch=${LLAMA_BATCH:-512}
ubatch=${LLAMA_UBATCH:-128}
threads=${LLAMA_THREADS:-4}
parallel=${LLAMA_PARALLEL:-1}
alias=${LLAMA_ALIAS:-$(basename "$model" .gguf)}
name=${LLAMA_SERVER_NAME:-llama-server-$port}
disable_fusion=${LLAMA_DISABLE_FUSION:-1}

mkdir -p "$CUDA_CACHE_DIR"
IFS=, read -ra arr <<< "$gpus"
if [ "${#arr[@]}" -eq 0 ]; then
  echo "empty GPU list" >&2
  exit 2
fi
devargs=()
for d in "${arr[@]}"; do
  devargs+=(--device "/dev/nvidia$d" --device "/dev/nvidia-rs-rmapi-gpu$d")
done
vis=$(seq -s, 0 $(( ${#arr[@]} - 1 )))

envargs=(
  -e "LD_LIBRARY_PATH=/host-cuda:/app"
  -e "CUDA_VISIBLE_DEVICES=$vis"
  -e "CUDA_DEVICE_ORDER=PCI_BUS_ID"
  -e "CUDA_CACHE_PATH=/cache"
  -e "GGML_CUDA_PDL=0"
)
if [ "$disable_fusion" = "1" ]; then
  envargs+=(-e "GGML_CUDA_DISABLE_FUSION=1")
fi
if [ "${LLAMA_ENABLE_P2P:-0}" = "1" ]; then
  envargs+=(-e "GGML_CUDA_P2P=1")
fi
if [ -n "${CUDA_SCALE_LAUNCH_QUEUES:-}" ]; then
  envargs+=(-e "CUDA_SCALE_LAUNCH_QUEUES=$CUDA_SCALE_LAUNCH_QUEUES")
fi
if [ -n "${GGML_CUDA_ALLREDUCE:-}" ]; then
  envargs+=(-e "GGML_CUDA_ALLREDUCE=$GGML_CUDA_ALLREDUCE")
fi

serverargs=(
  -m "$model"
  -c "$ctx"
  -b "$batch"
  -ub "$ubatch"
  -ngl 99
  -sm layer
  -t "$threads"
  -np "$parallel"
  --host 0.0.0.0
  --port "$port"
  --alias "$alias"
)
if [ -n "${LLAMA_FA:-}" ]; then
  serverargs+=(-fa "$LLAMA_FA")
fi
if [ -n "${LLAMA_API_KEY:-}" ]; then
  serverargs+=(--api-key "$LLAMA_API_KEY")
fi

cleanup() {
  timeout 12 podman stop -t 8 "$name" >/dev/null 2>&1 || true
  timeout 8 podman rm -f "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

run=(podman run --rm --name "$name" --entrypoint /app/llama-server
  --device /dev/nvidiactl --device /dev/nvidia-uvm
  --device /dev/nvidia-rs-rmapi-ctl --device /dev/nvidia-rs-uvm
  "${devargs[@]}"
  -p "$bind:$port:$port"
  -v /proc/driver/nvidia:/proc/driver/nvidia:ro -v /dev/char:/dev/char:ro
  -v "$HOST_CUDA_LIB:/host-cuda:ro" -v "$MODEL_DIR:/models:ro" -v "$CUDA_CACHE_DIR:/cache"
  "${envargs[@]}"
  "$LLAMA_IMAGE"
  "${serverargs[@]}"
  "$@")

echo "serving model=$model alias=$alias gpus=$gpus url=http://$bind:$port" >&2
if [ -n "${LLAMA_SERVER_TIMEOUT:-}" ]; then
  timeout -k 5 "$LLAMA_SERVER_TIMEOUT" "${run[@]}"
else
  "${run[@]}"
fi
rc=$?
cleanup
exit $rc
