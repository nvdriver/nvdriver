# PCIe peer access on two RTX 5060 Ti cards

On the same boot of our R620 driver, sending Nanbeige's tensor-parallel reductions directly between the GPUs increased prompt processing by 10.73–11.98%. Generating 128 tokens rose from 29.71 to 30.14 tokens/s. The stock driver and the nvdriver run with sharing disabled provide independent controls. These physical results belong to the [frozen driver][source]. The code submitted against upstream master has separate build, unit and emulated-device validation.

## Hardware and drivers

Two 16 GiB GB206 cards (`10de:2d04`) shared a PCIe host bridge (`PHB`). Proxmox VE 9.2.31 passed both cards via VFIO to one Q35/SeaBIOS guest with 52 vCPUs and 104,000 MiB RAM. The guest ran Ubuntu 26.10, Linux `7.3.0-11-generic` and NVIDIA 615.71.09 userspace. The experimental driver used signed 620.73.04 GSP/FSP firmware. The host assigned BAR1, the PCIe window into a card's memory, before starting the guest. [Configuration and module hash][configuration]

The Supermicro `SYS-6028U-TRT+` uses an `X10DRU-i+` motherboard (rev. `1.02B`). Both RTX 5060 Ti cards occupied ×16 connectors on the `AOC-2UR68-i2XT` riser.

| Chassis position | Riser label in host firmware | GPU address on Proxmox | Electrical slot width | Link under Qwen load |
| --- | --- | --- | --- | --- |
| 1 | `SLOT2` | `0000:05:00.0` | PCIe Gen3 ×16 | PCIe Gen3 ×8 |
| 2 | `SLOT1` | `0000:03:00.0` | PCIe Gen3 ×8 | PCIe Gen3 ×8 |

Supermicro’s chassis diagram and the host firmware number these two slots in opposite order. The host root-port capabilities confirm the electrical widths. Four readings during a stock-driver 64K Qwen run showed **8.0 GT/s per lane on eight lanes** at both GPUs and their root ports. [Host slot records](https://github.com/jimdawdy-hub/nvdriver/blob/bb4426b789734e0a18b8611cf663d247c2900780/reports/rtx-5060-ti/compat/bar16g/host-pcie-slots.json) · [Four under-load readings](https://github.com/jimdawdy-hub/nvdriver/blob/bb4426b789734e0a18b8611cf663d247c2900780/reports/rtx-5060-ti/compat/bar16g/stock-pcie-links.json) · [Supermicro chassis diagram](https://www.supermicro.com/manuals/superserver/2U/MNL-1641.pdf#page=81)

Stock 615.71.09 reported PCIe peer reads and writes unsupported in both directions with either window size. The experimental driver used `force_p2p=0 dyn_bar1_p2p=0` for peer off and `force_p2p=0x11 dyn_bar1_p2p=1` for peer on. Enabling peer access allows direct communication. NCCL still chooses the transport for each process. [Capability queries and controls][policy]

## Window size and transfers

| Measured on the frozen driver with peer access enabled | 256 MiB BAR1 per card | 16 GiB BAR1 per card |
| --- | ---: | ---: |
| Verified 256 KiB reads and writes | Both directions passed | Both directions passed |
| 256 MiB transfer | Peer setup rejected | Read 5.21 GB/s, write 5.23 GB/s in both directions |
| Historical Qwen cases completed | 0/24 | 24/24 |
| Historical DeepSeek cases completed | 0/7 | 7/7 |

The traced allocation was 2 MiB at offset 685,768,704 bytes. The peer rejected it at 256 MiB. Both GPUs accepted that same allocation at 16 GiB. With the larger windows, the frozen driver also passed 1 GiB data transfers. For a separate 256 MiB out-of-place NCCL all-reduce on the peer-enabled boot, automatic routing through system RAM reached 3.52 GB/s and direct routing reached 5.13 GB/s. The idle peer-disabled control reached 3.49 GB/s with the host bridge allowed. [Matched allocation][scratch] · [Transfer and NCCL tables][tables]

## Nanbeige4.3-33B Q5_K_M

Each cell is the median of five samples in tokens/s. Prompt processing reads the input. Generation produces new tokens. Model loading and trace collection ran outside the timed phases. [All 125 samples](nanbeige-timings.tsv)

| Configuration | Prompt 512 | Prompt 4,096 | Prompt 16,384 | Generate 128 |
| --- | ---: | ---: | ---: | ---: |
| Stock, tensor split | 1,016.15 | 995.34 | 908.95 | 29.93 |
| nvdriver peer off, tensor split | 1,012.96 | 989.55 | 905.74 | 29.69 |
| nvdriver peer on, NCCL through RAM | 1,017.98 | 989.41 | 906.51 | 29.71 |
| nvdriver peer on, NCCL direct | 1,139.97 | 1,107.57 | 1,003.82 | 30.14 |
| **Direct gain on the same boot** | **11.98%** | **11.94%** | **10.73%** | **1.44%** |
| Stock, layer split | 922.98 | 1,469.79 | — | 16.96 |
| nvdriver peer off, layer split | 919.35 | 1,467.95 | — | 16.98 |
| nvdriver peer on, layer split | 921.95 | 1,467.08 | — | 16.96 |

Allowing the shared host bridge selected `P2P/direct` on the peer-enabled boot. Adding `NCCL_P2P_DISABLE=1` to that same boot selected `SHM/direct`, which uses system RAM. Each of four untimed traces recorded 1,768 two-GPU all-reduces. The stock, disabled, forced-RAM and direct configurations returned byte-identical text for the same greedy prompt. The layer-split control showed little change. These measurements cover one model, quantization and topology. A PCIe P2P pass under host VFIO does not establish which address a guest with non-identity DMA translation would receive. [Commands, transport traces and output hashes][nanbeige]

### Reproduce the workload

Use llama.cpp `0ce7f213b`, NCCL `2.32.3+cuda13.4`, and model SHA-256 `2b10206e3ba0a6a8f88b8c23fdbc49e9efccb3331564e711e4fc2901b18288cc`. All 52 transformer layers and the output layer ran on the two GPUs. The recorded runtime used batch 2,048, microbatch 512 and 52 CPU threads. On the peer-enabled boot we alternated the direct and forced-RAM command order across five pairs of launches.

```sh
# Set MODEL to the Nanbeige4.3-33B Q5_K_M GGUF.
export NCCL_P2P_LEVEL=PHB
unset NCCL_P2P_DISABLE
llama-bench -m "$MODEL" -dev CUDA0/CUDA1 -ngl 99 -sm tensor -ts 1/1 \
  -fa on -ctk f16 -ctv f16 -p 512,4096 -n 128 -r 1 -v -o json
```

For the long prompt use `-p 16384 -n 0 -r 5`. For the system-RAM control run the same commands with `NCCL_P2P_DISABLE=1`. The three layer-split controls used `-sm layer -p 512,4096 -n 128 -r 5`. [Original command outputs and reduced NCCL traces][archive]

## Validation of the proposed upstream code

On upstream `5879d3b3`, the explicit-zero regression returned capability mask `0x47` on the PCIe pair fixture. The port returned zero and the expected disabled reason. The DMA regressions cover a translated requester address, aperture bounds and overflow, retiring overlapping partial unmaps once, and preserving adjacent 4 KiB pages and protection bits when splitting a 2 MiB leaf.

With Rust 1.100.0, formatting and Clippy passed. The workspace passed 1,429 tests and marked 150 ignored. Both code-generation checks passed. The strict module-gate fixtures passed 13 cases and the kernel archive suite passed five. The QEMU EDU guest passed MSI and INTx in both ordinary and strict Intel-IOMMU configurations. EDU exercises the software adapter. A physical two-GPU rerun of the current-master port remains open.

Arch Linux `7.1.5-arch1-2` built all four modules and passed the IBT-enforced production check. Ubuntu `7.3.0-11-generic` built and passed the same binary check on the compute module. The largest measured Rust stack frame was 1,016 bytes on both kernels. On 7.3 the full module set fails in the display module because its DRM atomic callbacks use the older parameter type. A clean checkout of upstream `5879d3b3` reproduced the same compile errors. On Ubuntu, the upstream and PR Rust objects both contain two `strlen` relocations in the existing IRQ `ColdRegistration::register` routine. The production checker accepts both objects.

## Source and scope

The complete R620 GB206 work, including the FSP boot sequence, firmware/API translations, compute bring-up and bench tools, is reviewable commit by commit. The [complete compressed source patch](r620-gb206-source.patch.gz) applies to `772fcf0a3c73f2511ea0235f1c0fe01ea238fddb` and reproduces Git tree `1465302275f5f5dc51c3454ac45d8d5041c41121` at `a7d6b73b`. Its uncompressed SHA-256 is `33f4d0c340ac0458375a5334361799da6e99e5c8f1ac933881db9ac39e3570ba`. To replay it, use a clean checkout of that base and pipe `gzip -dc r620-gb206-source.patch.gz` to `git apply --index`. Verify the result with `git write-tree`. The patch targets the recorded firmware and driver baseline. The current-master changes port the explicit PCIe-off policy and requester-side BAR1 DMA mapping onto upstream's segmented VRAM path. [Full source diff][compare] · [Plain-text patch][patch] · [All model results and recovery runbook][campaign]

[source]: https://github.com/jimdawdy-hub/nvdriver/tree/a7d6b73bef722254cfbb895e8247f586dece4552
[compare]: https://github.com/jimdawdy-hub/nvdriver/compare/772fcf0a3c73f2511ea0235f1c0fe01ea238fddb...a7d6b73bef722254cfbb895e8247f586dece4552
[patch]: https://github.com/jimdawdy-hub/nvdriver/blob/039b3a184da0ef973b0fc5c0c9a8f20a409b20f3/reports/rtx-5060-ti/compat/gb206-port.patch
[campaign]: https://github.com/jimdawdy-hub/nvdriver/blob/039b3a184da0ef973b0fc5c0c9a8f20a409b20f3/reports/rtx-5060-ti/README.md
[configuration]: https://github.com/jimdawdy-hub/nvdriver/blob/039b3a184da0ef973b0fc5c0c9a8f20a409b20f3/reports/rtx-5060-ti/compat/restored-stock-bar16g/stock-system-configuration.json
[policy]: https://github.com/jimdawdy-hub/nvdriver/blob/039b3a184da0ef973b0fc5c0c9a8f20a409b20f3/reports/rtx-5060-ti/compat/gb206-boot7-explicit-off.md
[scratch]: https://github.com/jimdawdy-hub/nvdriver/blob/039b3a184da0ef973b0fc5c0c9a8f20a409b20f3/reports/rtx-5060-ti/compat/bar16g/scratch-before-after.json
[tables]: https://github.com/jimdawdy-hub/nvdriver/blob/039b3a184da0ef973b0fc5c0c9a8f20a409b20f3/reports/rtx-5060-ti/compat/gb206-benchmark-tables.md
[nanbeige]: https://github.com/jimdawdy-hub/nvdriver/blob/039b3a184da0ef973b0fc5c0c9a8f20a409b20f3/reports/rtx-5060-ti/compat/nanbeige-tp-20261203/RESULTS.md
[archive]: https://github.com/jimdawdy-hub/nvdriver/blob/039b3a184da0ef973b0fc5c0c9a8f20a409b20f3/reports/rtx-5060-ti/compat/nanbeige-tp-20261203/measurements.zip
