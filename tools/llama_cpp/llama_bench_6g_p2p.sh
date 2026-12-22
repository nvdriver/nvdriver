#!/usr/bin/env bash
# Six-GPU llama-bench diagnostic with GGML_CUDA_P2P=1.
# P2P cleanup is fixed in nvidia_rs, but P2P-on is slower on GP104.
# Set LLAMA_DISABLE_FUSION=1 to reproduce the Gen 697 P2P-vs-off matrix.
# usage: llama_bench_6g_p2p.sh <name> <timeout_s> -- <llama-bench args...>
set -u
if [ "$#" -lt 2 ]; then
  echo "usage: $0 <name> <timeout_s> [-- <llama-bench args...>]" >&2
  exit 2
fi
name=$1
tsec=$2
shift 2
script_dir=$(cd "$(dirname "$0")" && pwd)
export LLAMA_ENABLE_P2P=1
exec "$script_dir/llama_bench.sh" "$name" "0,1,2,3,4,5" "$tsec" "$@"
