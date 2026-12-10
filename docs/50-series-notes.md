# GeForce RTX 50 series (Blackwell 2) — per-model status

This page records what has actually been observed on GB20x silicon. The README
table only shows the highest milestone reached on any model of the series; a
model missing from this page is untested, not unsupported, and a dial does not
mean every model of the series reached it. Evidence column links the report or PR.

| Model | Die | Observed on silicon | Not yet observed | Evidence |
|---|---|---|---|---|
| RTX 5090 / 5090 D | GB202 | — | everything | Blackwell 2 offline wiring only |
| RTX 5080 | GB203 (`10de:2c02`) | 2× cards, bare metal: master `vkCreateDevice` → `VK_ERROR_DEVICE_LOST`; Vulkan smoke and `ga10x_cuda_smoke` pass once PR #991 is stacked | display, PyTorch/NCCL | [#991](https://github.com/nvdriver/nvdriver/issues/991) comments (2× RTX 5080, GB203) |
| RTX 5070 Ti | GB203 (`10de:2c05`) | CUDA smoke pass in a VFIO guest with 620.73.04 userspace + 580 GSP-RM, `driver_version=auto` and `=620.73.04` ([#896](https://github.com/nvdriver/nvdriver/issues/896)); Vulkan 5/5 transfer+compute with #417 applied in a VFIO guest ([#991](https://github.com/nvdriver/nvdriver/issues/991)), and a bare-metal Vulkan smoke pass with #857+#417+#991 ([#991](https://github.com/nvdriver/nvdriver/issues/991) comment); GSP-RM 580 boot, open/close, clean unload, NVML stopping at `NV_ESC_RM_ALLOC` → `EBADF` ([#1242](https://github.com/nvdriver/nvdriver/issues/1242)) | desktop compositor parity, PyTorch/NCCL | [#896](https://github.com/nvdriver/nvdriver/issues/896), [#991](https://github.com/nvdriver/nvdriver/issues/991), [#1242](https://github.com/nvdriver/nvdriver/issues/1242) |
| RTX 5070 | GB205 (`10de:2f04`) | Vulkan in a VFIO guest: 20/20 smoke processes with #417+#991 stacked (`vulkaninfo` 1.4.312), plus CUDA smoke/matmul; PR #417's own head reported `DEVICE_LOST` | Vulkan drawing | [#991](https://github.com/nvdriver/nvdriver/issues/991) comments, [#417](https://github.com/nvdriver/nvdriver/pull/417) |
| RTX 5060 Ti | GB206 | live GSP boot, CUDA, direct PCIe P2P with 16 GiB BAR1 on a contributor build | same run on master | [#430](https://github.com/nvdriver/nvdriver/issues/430), [#499](https://github.com/nvdriver/nvdriver/issues/499), [#609](https://github.com/nvdriver/nvdriver/issues/609) |
| RTX 5060 | GB206 | — | everything | — |
| RTX 5050 | GB207 | level-0 first open only (`bringup=0`, `hardware_inventory=1`) | CUDA, Vulkan, display and connector bring-up ([#189](https://github.com/nvdriver/nvdriver/issues/189) is the open request for connector enumeration) | [#379](https://github.com/nvdriver/nvdriver/issues/379) |
| Laptop (5090–5050 Laptop) | GB20x mobile | — | everything | same GSP path; mobile power and display untested |
| GB10 (DGX Spark) | GB10B | — | everything | offline wiring only |

Notes:

- The 5070 Ti results come from the default `ga10x_gsp=1` path. Its first boot
  attempt asked for the GB202 FSP set (`bootloader-580.bin`, `fmc-580.bin`);
  that set was staged afterwards with `tools/extract_gsp_boot_ucode.py`, and
  the recorded boot loaded the 580 `gsp_ga10x.bin` (the `gsp_abi` image
  selection is overridden by the driver profile). Report #1242 records that
  sequence. The `ga10x_gsp=0` path (`gsp_bringup`'s own) was not used for
  these results.
- The 5070 Ti runs had the stock driver unloaded through sysfs unbind only; a
  stock-module `rmmod` livelocked this host twice and is not part of any result
  above.
- "Observed" means the listed step completed on physical hardware. It does not
  imply CUDA or display parity with stock; check `docs/PARITY_AND_UNLOCKS.md`.
