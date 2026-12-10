# GeForce RTX 50 series (Blackwell 2) — per-model status

This page records what has actually been observed on GB20x silicon. The README
table only shows the aggregate dial for the series; a model missing from this
page is untested, not unsupported. Evidence column links the report or PR.

| Model | Die | Observed on silicon | Not yet observed | Evidence |
|---|---|---|---|---|
| RTX 5090 / 5090 D | GB202 | — | everything | Blackwell 2 offline wiring only |
| RTX 5080 | GB203 | — | everything | same GSP-RM 580 boot path as the 5070 Ti now runs |
| RTX 5070 Ti | GB203 (`10de:2c05`) | GSP-RM 580 boot (retries `50a`/`506`/`50b`/`508`), `/dev/nvidia-rs-rmapi-gpu0` open/close, clean unload with `GSP halted`; fbcon bring-up in PR #857 | NVML/CUDA (NVML stops at `NV_ESC_RM_ALLOC` → `EBADF`), Vulkan | #1242 field report |
| RTX 5070 | GB205 | Vulkan transfer and compute | CUDA/UVM | PR #417 (merged) |
| RTX 5060 Ti | GB206 | live GSP boot, CUDA, direct PCIe P2P with 16 GiB BAR1 on a contributor build | same run on master | #430, #499, #609 |
| RTX 5060 | GB206 | — | everything | — |
| RTX 5050 | GB207 | level-0 first op | CUDA, Vulkan, display beyond connector bring-up | #379 |
| Laptop (5090–5050 Laptop) | GB20x mobile | — | everything | same GSP path; mobile power and display untested |
| GB10 (DGX Spark) | GB10B | — | everything | offline wiring only |

Notes:

- The 5070 Ti runs the default `ga10x_gsp=1` path, which boots the 580
  `gsp_ga10x.bin` and ignores `gsp_abi`; the `ga10x_gsp=0` FSP/FMC path was
  staged but not booted end to end.
- The 5070 Ti runs had the stock driver unloaded through sysfs unbind only; a
  stock-module `rmmod` livelocked this host twice and is not part of any result
  above.
- "Observed" means the listed step completed on physical hardware. It does not
  imply CUDA or display parity with stock; check `docs/PARITY_AND_UNLOCKS.md`.
