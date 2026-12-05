#!/usr/bin/env python3
"""Clock / power / throttle-bit probes for the V100-PCIE profile (read-only).

Mode `prefill` drives a live llama-server with `cache_prompt: false` and samples
nvidia-smi inside the prompt-processing window, so the reported clock and power
belong to prefill and not to idle or decode. Mode `gemm` saturates the card with
an FP16 tensor-core GEMM to find where the power cap actually bites.

No driver change, no clock or power-limit writes, no route restart: both modes
only issue ordinary inference/compute work and read nvidia-smi.

    python3 tools/bench/stock_clock_residency.py prefill
    python3 tools/bench/stock_clock_residency.py gemm

`gemm` needs torch; run it through the SM70 wrapper:

    unshare -rm /home/master/sm70-run.sh \\
        /home/master/venvs/freetoken-sm70/bin/python \\
        tools/bench/stock_clock_residency.py gemm
"""
import argparse
import collections
import json
import statistics
import subprocess
import threading
import time
import urllib.request

PARA = (
    "The quick brown fox jumps over the lazy dog while the clock tower strikes "
    "noon and the harbour cranes lift their loads in a slow deliberate rhythm. "
)

FIELDS = ",".join([
    "index", "clocks.sm", "power.draw", "utilization.gpu", "temperature.gpu",
    "clocks_throttle_reasons.active",
    "clocks_throttle_reasons.sw_power_cap",
])


def build_prompt(chars):
    return (PARA * (chars // len(PARA) + 1))[:chars]


def read_metrics(url):
    txt = urllib.request.urlopen(url, timeout=10).read().decode()
    out = {}
    for line in txt.splitlines():
        if line.startswith("llamacpp:") and " " in line:
            key, value = line.rsplit(" ", 1)
            try:
                out[key] = float(value)
            except ValueError:
                pass
    return out


class Sampler(threading.Thread):
    def __init__(self, interval=0.15):
        super().__init__(daemon=True)
        self.interval = interval
        self.samples = []
        self._stop = threading.Event()

    def run(self):
        while not self._stop.is_set():
            try:
                text = subprocess.check_output(
                    ["nvidia-smi", "--query-gpu=" + FIELDS,
                     "--format=csv,noheader,nounits"],
                    text=True, timeout=10)
            except Exception:
                time.sleep(0.2)
                continue
            stamp = time.time()
            rows = [[cell.strip() for cell in line.split(",")]
                    for line in text.strip().splitlines()]
            self.samples.append((stamp, rows))
            time.sleep(self.interval)

    def stop(self):
        self._stop.set()
        self.join(timeout=5)


def window(samples, t_from, t_to):
    """Per-GPU clock/power stats plus a histogram of the throttle bitmask."""
    per = collections.defaultdict(lambda: {"clk": [], "pwr": [], "util": [],
                                           "temp": [], "bits": collections.Counter()})
    for stamp, rows in samples:
        if stamp < t_from or stamp > t_to:
            continue
        for row in rows:
            gpu = int(row[0])
            per[gpu]["clk"].append(float(row[1]))
            per[gpu]["pwr"].append(float(row[2]))
            per[gpu]["util"].append(float(row[3]))
            per[gpu]["temp"].append(float(row[4]))
            per[gpu]["bits"][row[5]] += 1
    out = {}
    for gpu, acc in sorted(per.items()):
        clk = acc["clk"]
        out[gpu] = {
            "n": len(clk),
            "clk_mean": round(statistics.fmean(clk), 1),
            "clk_min": min(clk),
            "clk_max": max(clk),
            "clk_stdev": round(statistics.pstdev(clk), 1) if len(clk) > 1 else 0.0,
            "frac_ge_1370": round(sum(1 for c in clk if c >= 1370) / len(clk), 3),
            "pwr_mean": round(statistics.fmean(acc["pwr"]), 1),
            "pwr_max": max(acc["pwr"]),
            "util_mean": round(statistics.fmean(acc["util"]), 1),
            "temp_max": max(acc["temp"]),
            "throttle_bits": dict(acc["bits"]),
        }
    return out


def run_prefill(args):
    prompt = build_prompt(args.chars)
    sampler = Sampler()
    sampler.start()
    time.sleep(1.0)
    body = json.dumps({
        "model": args.model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": args.max_tokens,
        "temperature": 0,
        "cache_prompt": False,
        "stream": False,
    }).encode()
    results = []
    for rep in range(args.reps):
        before = read_metrics(args.metrics)
        request = urllib.request.Request(
            args.url, data=body, headers={"Content-Type": "application/json"})
        t0 = time.time()
        with urllib.request.urlopen(request, timeout=1800) as response:
            response.read()
        t1 = time.time()
        after = read_metrics(args.metrics)
        delta = {k: after.get(k, 0.0) - before.get(k, 0.0) for k in after}
        tokens = delta.get("llamacpp:prompt_tokens_total", 0.0)
        seconds = delta.get("llamacpp:prompt_seconds_total", 0.0)
        gen = delta.get("llamacpp:tokens_predicted_total", 0.0)
        gen_s = delta.get("llamacpp:tokens_predicted_seconds_total", 0.0)
        # The window is the prompt-processing interval from the server's own
        # counters, not wall clock, so decode does not leak into the clock mean.
        stats = window(sampler.samples, t0 + 0.05, t0 + seconds) if seconds > 0 else {}
        record = {
            "rep": rep + 1,
            "prompt_tokens": int(tokens),
            "prompt_seconds": round(seconds, 3),
            "prefill_tok_s": round(tokens / seconds, 1) if seconds else None,
            "gen_tokens": int(gen),
            "gen_tok_s": round(gen / gen_s, 1) if gen_s else None,
            "wall_seconds": round(t1 - t0, 3),
            "gpu": stats,
        }
        results.append(record)
        print(json.dumps(record), flush=True)
        time.sleep(args.gap)
    sampler.stop()
    return results


def run_gemm(args):
    import torch

    torch.cuda.set_device(args.device)
    dev = f"cuda:{args.device}"
    n = args.gemm_n
    a = torch.randn(n, n, device=dev, dtype=torch.float16)
    b = torch.randn(n, n, device=dev, dtype=torch.float16)
    torch.cuda.synchronize()
    sampler = Sampler()
    sampler.start()
    time.sleep(0.8)
    for _ in range(50):
        torch.mm(a, b)
    torch.cuda.synchronize()
    iterations = 0
    t0 = time.time()
    while time.time() - t0 < args.gemm_seconds:
        for _ in range(20):
            torch.mm(a, b)
        torch.cuda.synchronize()
        iterations += 20
    t1 = time.time()
    sampler.stop()
    tflops = iterations * (2 * n ** 3) / 1e12 / (t1 - t0)
    stats = window([(s, rows) for s, rows in sampler.samples], t0 + 0.5, t1)
    return {"iterations": iterations, "seconds": round(t1 - t0, 3),
            "tflops": round(tflops, 1), "gpu": stats}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["prefill", "gemm"])
    parser.add_argument("--url", default="http://127.0.0.1:18080/v1/chat/completions")
    parser.add_argument("--metrics", default="http://127.0.0.1:18080/metrics")
    parser.add_argument("--model", default="voyager/bonsai25-27b")
    parser.add_argument("--chars", type=int, default=120000)
    parser.add_argument("--reps", type=int, default=5)
    parser.add_argument("--max-tokens", type=int, default=16)
    parser.add_argument("--gap", type=float, default=6.0)
    parser.add_argument("--gemm-n", type=int, default=4096)
    parser.add_argument("--gemm-seconds", type=float, default=6.0)
    parser.add_argument("--device", type=int, default=0)
    args = parser.parse_args()
    if args.mode == "prefill":
        print(json.dumps(run_prefill(args), indent=1))
    else:
        print(json.dumps(run_gemm(args), indent=1))


if __name__ == "__main__":
    main()
