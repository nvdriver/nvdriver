# Stock clock residency during prefill (V100-PCIE-32GB, 2026-12-04)

Board: 2x Tesla V100-PCIE-32GB (`10de:1db6`), 250 W cap, 877 MHz HBM,
PCIe Gen3 x16, no NVLink. Driver 580.178.04, kernel `7.2.9-2-cachyos-server`.

Workload: the live Bonsai 2.5 route (PrismML b12128 native sm_70), 262144
context, f16 KV, tensor split 1,1, MTP `n-max 3`, ~34 GiB resident across both
cards. The measurement therefore sees the production shape, not an idle bench.

Question: does stock hold its 1380 MHz rated boost through a real prefill, or
does the 250 W cap pull it down? #367 attributes a ~9% prefill loss to the
fork's 1290 MHz P0 cap, and a single-run PCIe comment reports 2.2-2.9%; neither
logs SM clocks under load, so throttling is not excluded by either.

## Method

- One 23,566-token prompt per rep, `cache_prompt: false`, so every rep
  reprocesses the full prompt and the server's counters show it.
- Throughput from llama.cpp `/metrics` deltas
  (`prompt_tokens_total` / `prompt_seconds_total`), not wall clock.
- `nvidia-smi` polled at ~6 Hz; samples are filtered to
  `[request_start + 0.05 s, request_start + prompt_seconds]`, i.e. the
  prompt-processing interval only, so decode and idle do not enter the mean.
- Throttle state from `clocks_throttle_reasons.active`.

## Results

| rep | prompt tokens | prompt s | prefill tok/s | GPU0 clock mean | GPU0 frac >= 1370 | GPU0 W mean/max | GPU1 W mean/max |
|----:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 23566 | 19.024 | 1238.8 | 1380.0 | 1.000 | 165.8 / 237.7 | 178.9 / 247.7 |
| 2 | 23566 | 19.035 | 1238.0 | 1376.8 | 0.963 | 173.4 / 235.9 | 186.7 / 255.4 |
| 3 | 23566 | 19.023 | 1238.8 | 1380.0 | 1.000 | 175.7 / 238.1 | 189.3 / 244.9 |
| 4 | 23566 | 19.040 | 1237.7 | 1378.6 | 0.991 | 171.9 / 236.8 | 185.0 / 253.3 |
| 5 | 23566 | 19.083 | 1234.9 | 1380.0 | 1.000 | 178.3 / 248.9 | 189.3 / 254.8 |

Mean 1237.6 tok/s, spread 3.9 tok/s (0.3%). Mean SM clock 1379.5-1380.0 MHz;
the sub-1370 fractions are single transition samples at the window edge (the
idle clock is 1230 MHz), not sustained dips. Mean power 166-189 W per card,
peaks 236-255 W.

Throttle-reason run, same prompt, 19.25 s, 107 samples in the window:

| GPU | `clocks_throttle_reasons.active` | clock mean (min-max) | power mean/max |
|---|---|---|---|
| 0 | `0x0` 107/107 | 1379.6 (1357-1380) | 172.3 / 233.1 |
| 1 | `0x0` 104/107, `0x4` 3/107 | 1379.2 (1357-1380) | 181.9 / 251.7 |

`0x4` is SW power cap. GPU1 touches it on 3 of 107 samples; GPU0 never does.

## Fact

Stock 580.178.04 holds 1380 MHz through 19 s of continuous prefill with the
250 W cap not binding: 0/107 throttle samples on GPU0 and a mean draw 70 W
below the limit. The cap is not what limits this workload, so a 1290 MHz
comparison on this board is a clock-sensitivity measurement, not a
throttling measurement.

Corollary for measurement quality: with `cache_prompt: false` and counter
deltas, prefill repeats to 0.3% here, which is tight enough to resolve a 2-3%
A/B with three interleaved reps.

## Limits

- Stock arm only. The fork arm (P0 ndiv 172, 1290 MHz) needs the hardware
  window before it can be measured on the same session.
- One board and one model shape; a denser, higher-FLOP prefill can sit higher
  on the power curve (see the cap-headroom section in the addendum commit).

## Repro

`tools/bench/stock_clock_residency.py prefill` (defaults: the live route's
upstream port 18080, 120000 prompt chars, 5 reps).

## Addendum: where the 250 W cap does bind

Method: 4096^3 FP16 tensor-core GEMM on GPU0 with GPU1 idle as a control,
3700 iterations in 6.01 s, same 6 Hz sampling and the same throttle-bit query.
Run through the SM70 wrapper (`tools/bench/stock_clock_residency.py gemm`).

| metric | value |
|---|---|
| iterations / wall | 3700 / 6.01 s |
| achieved | 84.5 TFLOPS (75% of the 112 TFLOPS PCIe FP16 peak) |
| GPU0 clock | 1235 MHz mean (1222-1245) |
| GPU0 power | 244.8 W mean, 252.0 W max |
| GPU0 throttle bits | `0x0` 22/44, `0x4` 22/44 |
| GPU1 control | 1230 MHz, 41.1 W, `0x0` 44/44 |

## Fact

Under tensor saturation the card gives up 10.5% of clock to the 250 W cap
(1380 -> 1235 MHz), which is larger than the 6.5% the fork gives up at P0
ndiv 172. A power-bound kernel is therefore *faster* at 1290 than at a stock
1380 that is cap-throttled to ~1235, while a kernel below the knee loses the
full clock ratio.

The 166-189 W prefill measured above sits below the knee, so the fork's 1290
arm will not throttle: any A/B on this route measures clock sensitivity alone.

Bound: 84.5 TFLOPS is an upper bound on achievable tensor utilization, so a
real prefill (a 31B q4_0 at ~685 tok/s is ~42 TFLOP/s) stays under the knee and
under the cap.
