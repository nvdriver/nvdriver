#!/usr/bin/env bash
# Six-GPU llama-bench baseline with GGML_CUDA_DISABLE_FUSION=1.
# usage: llama_bench_6g_fusion_off.sh <name> <timeout_s> -- <llama-bench args...>
set -u
if [ "$#" -lt 2 ]; then
  echo "usage: $0 <name> <timeout_s> [-- <llama-bench args...>]" >&2
  exit 2
fi
name=$1
tsec=$2
shift 2
script_dir=$(cd "$(dirname "$0")" && pwd)
export LLAMA_DISABLE_FUSION=1
exec "$script_dir/llama_bench.sh" "$name" "0,1,2,3,4,5" "$tsec" "$@"
