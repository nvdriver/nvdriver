# llama.cpp benchmark wrappers

Containerized llama.cpp benchmark and server wrappers for a multi-GPU
NVIDIA host running `nvidia_rs` with the reference NVIDIA userspace libraries.

The wrappers expose only the selected `/dev/nvidia*` and
`/dev/nvidia-rs-rmapi-gpu*` nodes inside the container, mount `MODEL_DIR`
read-only at `/models`, mount `HOST_CUDA_LIB` read-only at `/host-cuda`, and
mount a writable CUDA JIT cache at `/cache`. Every run is bounded with
`timeout -k 5` and cleans up its container by name.

## Recommended configuration

- fusion **ON** unless a model specifically requires fusion disabled
- `GGML_CUDA_P2P` **off** (P2P-on was slower in measurements)
- layer split (`-sm layer`), `-t 4`, Flash Attention auto/on, `GGML_CUDA_PDL=0`
- default poll, graph chunk, graph opt, and launch queues

Example:

```sh
cd /path/to/nvdriver
./tools/llama_cpp/llama_bench_6g.sh qwen_run 650 -- \
  -m /models/Qwen3.6-35B-A3B-Uncensored-HauhauCS-Aggressive-Q8_K_P.gguf \
  -ts 0.1829268293/0.1951219512/0.1707317073/0.1707317073/0.1219512195/0.1585365854 \
  -p 16 -n 16 -r 1 -ngl 99 -sm layer -t 4 -v
```

## Wrappers

| Script | Purpose |
|---|---|
| `llama_bench.sh` | Core wrapper: `llama_bench.sh <name> <host_gpu_list> <timeout_s> -- <args...>`. Exposes only the listed host GPUs (container ordinals 0..N-1). |
| `llama_bench_6g.sh` | All six GPUs, recommended fusion-on config. |
| `llama_bench_6g_fusion_off.sh` | Same six GPUs with `GGML_CUDA_DISABLE_FUSION=1` for baseline comparison. |
| `llama_bench_6g_p2p.sh` | Same six GPUs with `GGML_CUDA_P2P=1` (diagnostic; set `LLAMA_DISABLE_FUSION=1` for the P2P matrix). |
| `llama_bench_good4.sh` | Host GPUs `0,1,3,4` for four-GPU models. |
| `llama_server.sh` | Serve a GGUF model via `llama-server` with an OpenAI-compatible `/v1` API; defaults to Muse Glimmer 1.5 on two GPUs with fusion disabled. |

## Environment overrides

- `MODEL_DIR` (default `/models`)
- `CUDA_CACHE_DIR` (default `$HOME/.cache/llama-cuda`)
- `HOST_CUDA_LIB` (default `/usr/lib/x86_64-linux-gnu`; point at the directory containing the vendor `libcuda.so` if different)
- `LLAMA_IMAGE` (default `ghcr.io/ggml-org/llama.cpp:full-cuda`)
- `LLAMA_DISABLE_FUSION=1`
- `LLAMA_ENABLE_P2P=1`
- `LLAMA_DISABLE_GRAPHS=1`
- `CUDA_SCALE_LAUNCH_QUEUES=4x`
- `GGML_CUDA_ALLREDUCE=internal` (tensor split without NCCL; much slower on GP104)

## Serving an OpenAI-compatible endpoint (`llama_server.sh`)

`llama_server.sh` serves Muse Glimmer 1.5 by default (two GPUs, fusion OFF,
context 8192, port 8080, published on 127.0.0.1):

```sh
cd /path/to/nvdriver
./tools/llama_cpp/llama_server.sh
```

It prints the URL and runs in the foreground; use Ctrl-C to stop and clean
up the container. The built-in web UI is at `http://127.0.0.1:8080`, and the
OpenAI-compatible endpoints are under `/v1`:

```sh
curl -s http://127.0.0.1:8080/v1/models

curl -s http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "Muse-Glimmer-1.5-30B-UD-Q4_K_XL",
    "messages": [{"role": "user", "content": "Hello"}],
    "max_tokens": 64,
    "stream": false
  }'
```

Python with `openai`:

```python
from openai import OpenAI
client = OpenAI(base_url="http://127.0.0.1:8080/v1", api_key="no-key")
r = client.chat.completions.create(
    model="Muse-Glimmer-1.5-30B-UD-Q4_K_XL",
    messages=[{"role": "user", "content": "Hello"}],
)
print(r.choices[0].message.content)
```

Speed-first Bonsai configuration:

```sh
LLAMA_MODEL=/models/hf-ternary-bonsai-2.5-27b/Ternary-Bonsai-2.5-27B-Q2_0.gguf \
LLAMA_DISABLE_FUSION=0 LLAMA_ALIAS=Ternary-Bonsai-2.5-27B \
  ./tools/llama_cpp/llama_server.sh
```

The default `-b 512 -ub 128` is deliberate: Muse on the two-GPU split has
only ~600 MiB free on GPU1 (weights 7012/7214 of 7816 MiB), and
llama-server's default `-b 2048 -ub 512` caused CUDA OOM during startup
warmup on GPU1. Verified server result on Muse: prompt 94.69 t/s, eval
11.27 t/s (8 generated tokens, 158-token prompt) with `-b 512 -ub 128`.

Useful overrides: `LLAMA_PORT=18080`, `LLAMA_CTX=16384`, `LLAMA_BATCH` /
`LLAMA_UBATCH`, `LLAMA_HOST=0.0.0.0` for LAN access,
`LLAMA_GPUS=0,1,2,3,4,5` for a six-GPU model, and `LLAMA_FA=on` to force
Flash Attention. For a bounded test run:

```sh
LLAMA_SERVER_TIMEOUT=45 \
LLAMA_MODEL=/models/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-F16.gguf \
LLAMA_GPUS=0 LLAMA_DISABLE_FUSION=0 LLAMA_PORT=18080 LLAMA_CTX=512 \
  ./tools/llama_cpp/llama_server.sh
```

### Muse Glimmer 1.5 context limits

Muse's native context is 1,048,576 tokens (13 global attention layers +
39 SWA-2048 layers, f16 KV, ~1 KiB/token/layer). Context capacity is
VRAM-limited:

- Default two-GPU split (`LLAMA_GPUS=0,1`, `-b 512 -ub 128`): max usable
  `LLAMA_CTX=22016`; `LLAMA_CTX=22272` fails during warmup on GPU1.
- All six GPUs (`LLAMA_GPUS=0,1,2,3,4,5`): full native
  `LLAMA_CTX=1048576` verified ready/warmup clean.

Example for full 1M context (uses all six GPUs, slower per token than the
two-GPU default):

```sh
LLAMA_GPUS=0,1,2,3,4,5 LLAMA_CTX=1048576 ./tools/llama_cpp/llama_server.sh
```

## Reference measurements

All runs used `-p 16 -n 16 -r 1 -ngl 99 -sm layer -t 4 -v`, bounded
timeouts, and health checks after each run. `pp16`/`tg16` are tok/s.
Results from a GP104 test system (6× GTX 1070 Ti) are shown for reference.

| Model / quant | GPUs / flags | pp16 | tg16 | Notes |
|---|---|---:|---:|---|
| Qwen3.6-35B-A3B Q8_K_P | 6, fusion ON | 35.80-39.82 | 15.33-16.72 | six-GPU baseline |
| Ornith-1.5-35B-A3B Q8_0 | 6, fusion ON | 38.29 | 14.59 | MoE alternative |
| Qwen4-35B-A3B UD-Q5_K_XL | 6, fusion ON | 5.72 | 7.45 | slow on GP104 |
| Muse Glimmer 1.5 30B UD-Q4_K_XL | 2, fusion OFF | 83.93 | 11.41 | best capability/speed; fusion ON aborts on Pascal |
| Ternary-Bonsai-2.5-27B Q2_0 | 2, fusion ON | 78.58 | 16.22 | speed-first; also fits on one GPU |
| NemoChonk-Nano-95B-A7B UD-IQ3_XXS | 6 | FAIL | FAIL | `cudaErrorNotSupported` in `ggml_cuda_mul_mat_q` on GP104 |

Recommended primary: **Muse Glimmer 1.5 30B UD-Q4_K_XL** on two GPUs with
fusion disabled. Speed-first alternative: **Ternary-Bonsai-2.5-27B Q2_0** on
two GPUs with fusion enabled. Example Muse invocation:

```sh
LLAMA_DISABLE_FUSION=1 ./tools/llama_cpp/llama_bench.sh muse2g "0,1" 300 -- \
  -m /models/hf-muse-glimmer-1.5-30b/Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf \
  -p 16 -n 16 -r 1 -ngl 99 -sm layer -t 4 -v
```

## Safety

Before and after hardware runs check `/proc/sys/kernel/tainted` (expect 4096),
zero new kernel oopses, six parked `I nvidia_rs_rt0..rt5`, only `nvidia_rs`,
and six GPUs. A timed-out client is a stop signal; do not force-kill a hung
`cudaFree` without planning a reboot. Never reset GPUs via sysfs/setpci.
