# Forum and vendor-community sweep, all languages (2026-12-06)

Scope: the outstanding items of the GV100 PMU V/F run (PR #534, issues #353 /
#543): the VOLT/BOARDOBJ_GRP_CMD halt, the class-0x25 client loop, the
per-card V/F curve, HBM clocks, and Xid 62. Sources: web search across EN,
ZH, RU, DE, FR, JA, KO, ES, plus the Chinese-language GitHub research
repositories. No hardware was touched.

## Result in one line

No forum, in any language, has solved the V100 PMU VOLT halt. Two findings do
change the run: an upstream comment reports that the Xid 62 payload is a PMU
crash record (PC + return addresses; the exact mapping still needs a full V100
line), and the Chinese VBIOS community sets 1785 MHz / measures 1777 MHz on an
SXM2-16GB at factory voltage through the XBAR field (a benchmark/fallback, not
a replacement for the PCIe rail path).

## Language-by-language

| Lang | Source | Content | Relevance |
|---|---|---|---|
| ZH | `scvxzf1/v100-vbios-research` | SXM2-16GB, VBIOS `88.00.4F.00.09`: `/proc/driver/nvidia/registry` `vbios` override; power 300→350 W; core 1530→**1785 MHz set / 1777 MHz measured at factory voltage** (+15.5% TF/s); XBAR `0x31597` is the real lever; A0/P38 inert; 1912 clamp; VFE table `0x3200E` | Independent confirmation that 1530 is policy, not silicon, and that >1530 is reachable without PMU VOLT **on that SKU**. The PCIe-32GB card has a different VBIOS/factory VID/250 W cap, so it is a benchmark and fallback, not a drop-in. |
| ZH | `xmm2333/Tesla-v100-vbios-research` | A0 + VFE-offset method, `Max Clocks = 1912 + A0`, 1785 ceiling; warns it is completed by AI | Cross-check of the VFE model; different firmware revision. |
| ZH | `1CatAI` V100 handbook (1catai.com) | 24 cards: 1053 MHz on 16 Samsung cards, 1107 on Hynix, 350 W, ECC on, 1 h per card + CPU readback + P2P | Per-card variance is large. GPU0's DBE at 1053 MHz is inside the observed distribution; do not generalise another card's 1053 pass to GPU0. |
| ZH | `FBR-ROM/FBR-RAM-Downloader` | BAR0 HBM PLL write `0x98BC98` (multicast), 1053/1080 MHz, no flash/reload | Alternative HBM lever with the same per-card risk; stock 877 remains the Voyager policy. |
| ZH | Chiphell | V100 server/cooling/used-card threads only | no PMU content. |
| ZH | `Cool3reeze/nvdriver` fork | No open issues/PRs; last push 2026-12-04 at upstream `f983e916` | Nothing outstanding on the China fork. |
| EN | NVIDIA Xid catalog; DEV.to; NVIDIA Developer Forums | Xid 62 = `PMU_HALT_ERROR`, immediate action `RESET_GPU`; threads on RTX 2060/2080 Ti/3090/5080 and V100 chipset-slot freezes | Confirms the classification; no fix known. |
| EN | `NVIDIA/open-gpu-kernel-modules#1307` (comment by EmilioGinzo) | The eight Xid 62 words are a PMU crash record; the middle words are the faulting PMU PC + four return addresses; the trailing pair is EXCI/DBG | **New lead.** Our #353 payload ends `… 00000011 00000000`. The source places the PC and return addresses before that pair, but the exact word mapping still has to be validated against a full V100 Xid 62 line. Capture the whole line before reset. |
| EN | `r/linuxhardware`: "Used Tesla V100 keeps hitting Xid 62 — same payload signature on 3 driver builds, 2 kernels, idle and under load" | V100-specific recurring Xid 62 (title; full page 403) | A used-card hardware-fault baseline to compare payloads against. |
| EN | `Derick2k/ai-server-v100s` ADR 0017 | V100 Xid 62 caused by an uncorrectable DBE (Xid 48/171) → page-retire failure (64) → PMU halt; "the halted state survives reboots/power-cuts; the card is not recoverable" | Strong warning for GPU0 (1 blacklisted page, 1865 SBE / 4764 DBE): never re-open HBM overclocking. |
| EN | `vramshare` / `drmshare` troubleshooting | V100 Xid 62 when another card reads its memory through an AMD chipset slot; power-cycle recovery; sysrq reboot | Distinguishes a PCIe-topology Xid 62 from our VOLT-command halt; Voyager's cards are on CPU lanes. |
| EN | `TheSOV/mc62-g40-quad-3090` | Xid 62 on converted 3090s; identical payload every time; sysfs FLR recovery; P-state-drop trigger | Payload-identity and recovery techniques; not V100. |
| DE | ComputerBase, 2026-12-02 | Mainstream article on NVDRIVER: V100 trigger, HBM 1107 MHz (+26% BW), default GPC back to **1290** after 2/8 cards unstable at 1425 | External validation of the conservative 1290 default and the 250 W profile; useful citation for PR #534. |
| DE | Hardwareluxx | V100 PCIe 250 W vs SXM2 300/450 W; V100S 1134 GB/s | Confirms the 250 W cap is the SKU limit. |
| JA | PC Watch, 2026-10/11 | V100 LLM builds (Strata), 580 is the last driver branch, CUDA 12.x max; no PMU/overclocking | Context only; reinforces the 580 pin. |
| KO | Quasarzone | Used V100 AI-server threads; no PMU/overclocking | Nothing to import. |
| RU | overclockers.ru, ixbt | V100 news/LLM interest only; no V100 PMU/overclock threads | Nothing to import. |
| FR | hardware.fr | V100 PCIe launch news only | Nothing. |
| ES | noticias3d | No results | Nothing. |

## What changes for the run

1. **Xid 62 payload capture — new first-class debugging action.** On the next
   halt, save the complete `NVRM: Xid (PCI:...): 62, w0 … w7` line before any
   reset. Per `open-gpu-kernel-modules#1307`, the middle words are the faulting
   PMU PC and return addresses; the exact word order must be validated on a
   full V100 line before it is used to settle the 0x560 (ICD 0x0e) versus
   0x25d86 (ICD 0x15) ambiguity in #353.
2. **Chinese VBIOS path is the benchmark/fallback.** On SXM2-16GB, XBAR plus
   the registry override reaches 1785 MHz set / 1777 MHz measured at factory
   voltage without PMU VOLT. It is not a drop-in for the PCIe-32GB/250 W card
   and is outside the driver-port scope, but it is the number to beat and a
   fallback if the VOLT path stalls.
3. **HBM safety is reinforced.** 1053/1107 MHz is per-card; GPU0 already took
   a DBE at 1053, and a DBE→Xid 62 can be unrecoverable. Keep GPU0 at stock
   877 MHz.
4. **No public fix for the VOLT halt.** The only leads remain the full
   Perf→Pmgr→VOLT→Therm→CLK→Perf replay (TheGeekFreaks, 8×SXM2) and the
   Xid-payload decode. This is consistent with the OEM-REA-only split.
5. **PR #534 body.** Cite ComputerBase (1290 default, 1425 instability on
   2/8 cards) and the Chinese VBIOS research as external validation, and add
   the payload capture to the next-window checklist.

## Sources

- https://github.com/scvxzf1/v100-vbios-research
- https://github.com/xmm2333/Tesla-v100-vbios-research
- https://1catai.com/results/v100-overclock/
- https://github.com/FBR-ROM/FBR-RAM-Downloader
- https://github.com/Cool3reeze/nvdriver
- https://docs.nvidia.com/deploy/xid-errors/analyzing-xid-catalog.html
- https://github.com/NVIDIA/open-gpu-kernel-modules/issues/1307
- https://www.reddit.com/r/linuxhardware/comments/1x9s0ad/
- https://github.com/Derick2k/ai-server-v100s/blob/main/docs/adr/0017-p100-hbm-ecc-death-titan-x-stopgap.md
- https://github.com/Cinderella-Man/vramshare/blob/main/docs/troubleshooting.md
- https://github.com/TheSOV/mc62-g40-quad-3090/blob/main/docs/gpu-xid62-pmu-halt.md
- https://www.computerbase.de/news/grafikkarten/nvdriver-ki-hilft-nvidias-gpu-beschraenkungen-auszuhebeln.100637/
- https://www.hardwareluxx.de/index.php/news/hardware/grafikkarten/43428-nvidia-stellt-die-pci-express-variante-der-tesla-v100-vor.html
- https://pc.watch.impress.co.jp/docs/column/nishikawa/2147537.html
- https://quasarzone.com/bbs/qf_vga/views/7028239
- https://overclockers.ru/ , https://www.ixbt.com/
- https://www.hardware.fr/news/15167/tesla-v100-decline-pcie.html
