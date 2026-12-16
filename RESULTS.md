# Results

## 2026-12-16 — Activation invariant table (handoff 1797411411, read-only pass)

Scope: what stock 580.178.04 does to establish ACR/WPR on GM204, what we do,
and where they diverge. Citations: repo file:line, disassembly cache
`/tmp/opencode/nvk-dasm.txt` (580.178.04 `nvidia/nv-kernel.o_binary`), the
original live MMIO trace `reports/original-mmiotrace-b3-first/b3-bar0.txt`
(different board, used only for sequence shape), and journal note ids
(printed without the underscore: `bringup note 4d5800b1 ...`).

### Invariant table

| # | rule | citation | what we do today | match? |
|---|---|---|---|---|
| 1 | First-open engine reset on OBJMC+0x130: clear PCI_COMMAND BUS_MASTER; `PMC_ENABLE = (rd & ~0x100) \| 0x10000`; clear 0x1000 (bit 12) unless skip GR; set 0x1000\|0x100 and write; `MC 1c0 = rd(PMC_ENABLE) \| 0x2000_000c`; snapshot `PMC_INTR_EN_0` (0x140), abort unless `& !3 == 0`; write `PMC_ENABLE = 0xffffffff` (with optional clears 0x40000000 / 0x100000); read back `gpu_de8` | `mc_reset.rs:303-347`; `_nv043608rm` at `7adb10` in nvk-dasm.txt; trace `W 000200 0xffffffff` … `R 000200 0x5fecdff1` at b3-bar0.txt:139244 | `gm107_reset_all_engines` (same shape), note `4c4701a1 = gpu_de8` (adapter_start.rs:2513) | PARTIAL — see row 2 |
| 2 | The reset function also clears bits 0x40 (6), 0x80 (7), 0x200000 (21) of the same local holding the enable word and later sets 0x40 and 0x200000 (`andl $0xffffffbf,0x24(%rbp)`, `andl $0xffffff7f,0x24(%rbp)`, `and $0xffdfffff,%r8d`, `orl $0x40,0x24(%rbp)`, `or $0x200000,%r8d`) | nvk-dasm.txt `_nv043608rm`: 7adc10, 7adc2a, 7adc4b, 7add36, 7add71 | **no such operations; our constants cover only bits 5, 8, 12, 16, 20, 30** | **NO — top candidate** |
| 3 | `PMC_ENABLE` readback after `0xffffffff` is the fused/implemented engine mask, not the written value | b3 trace: write ffffffff, read 5fecdff1 (line 139244); our runs: good `dc2df1e1`, bad `c0013020` | note `4c4701a1`; bits only-in-good = {0,6,7,8,14,15,18,19,21,26,27,28} | divergence observed; cause UNVERIFIED |
| 4 | Interrupt snapshot gate before the final enable: read 0x140 must have `& !3 == 0` | `mc_reset.rs:332-338`; trace `R 000140 0x0` before `W 000200 0xffffffff` | same check; `PMC_INTR_EN_0 = 0` in our runs | YES |
| 5 | WPR region placement: first-fit from 256 KiB, 256 KiB aligned, instance target | nouveau `gm200.c:169` (MIT, cross-check only) | was `BELOW_TOP` 128 MiB (`maxwell_wpr.rs` before b095f88d); now `FIRST_FIT = 0x40000` (b095f88d) | changed; stock binary UNVERIFIED (user: placement is not the cause) |
| 6 | WPR image written via BAR aperture, not PRAMIN | nouveau `acr/base.c:299` (`nvkm_kmap`/`wobj`) | was `pramin::Window`; now `bar1_bringup::write_vram` (b095f88d) | changed; stock binary UNVERIFIED |
| 7 | WPR verified against start/limit registers, not VRAM bytes | nouveau `gm200_acr_wpr_check`, `acr/base.c:105`; our `wpr1_bounds` reads 0x10_cd4 (idx 2 → start, end) measured on M40 | was 40 KiB byte compare → STAGE 57 detail 0x6000 / 0x6140 (15 Dec 16:40); now `ST_WPR1_BOUNDS` 0x3d against `region.primary .. +REGION_BYTES-1` (b095f88d) | changed |
| 8 | Undecoded reads answer with a PRI fault word `0xbad0_xxxx` | observed 0xbad00100 at 0x4_6000 / 0x4_6048 and 0xbad00200 at `0x2284+8*7`; `gpu/bar0_poll.rs::is_pri_fault_word` (mask 0xfff0_0000 == 0xbad0_0000) | rejects in pramin `select`/`current`/`observe_window` (45468172) | YES (verified against hardware) |
| 9 | PBDMA register blocks: only 3 exist here (0x4_0000, 0x4_2000, 0x4_4000); PFIFO window ends at 0x4_46000 | notes 0200..0218 (run 4): 0x262c = 0, 0x4_46000 = 0xbad00100, 0x204 = 0x7, 0x2004 = 3 | `clear_pfifo_pbdma_intrs` loop over 0..14 now `break`s at a PRI fault word (0fe55b5c) | YES |
| 10 | CCSR channel enable = read-modify-write of 0x400 at `0x800004 + 8*chid` | stock `_nv040207rm` (or $0x4,%ah after read); ours `legacy_hal.rs:1969` | `enable()` RMW | YES (but bit does not persist — see note 02a2) |
| 11 | Channel 0 is bound to runlist 0 (instance `0x800d7817`, ctl field 19:16 = 0) but its control word reads back 0x1, not stock's 0x11000001 for a loaded channel; enable read was cur=0 → wrote 0x400 → read back 0x1 | notes 0240..0257 (CCSR array), 02a0/02a1/02a2; stock value 0x11000001 from earlier session | same RMW | divergence observed; cause UNVERIFIED (ordering probes 02a3..02a7 now in tree, unrun) |
| 12 | PBDMA enable mask 0x204 = 7 (bits for the 3 PBDMAs), 0x2a04 reads 0x800003ff | notes 0230/0231; nouveau `gk104_fifo_init_pbdmas` writes `0xbfffffff` into 0x2a04 | nothing writes 0x2a04 | divergence candidate (post-activation) |

### Q1–Q7 verdicts

- **Q1 activation gate** — PARTIAL. Gate = devinit/activation state before
  any WPR write; our path is `adapter_start.rs::activate_legacy` after
  `maxwell_devinit=2`. Which register read stock requires and what it does if
  not: UNVERIFIED (not yet located in the binary).
- **Q2 divergence point** — VERIFIED: the register is `PMC_ENABLE 0x200`
  (`mc_reset.rs:294`, `gpu_de8` = `read32(PMC_ENABLE)` at line 343-344,
  printed as `4c4701a1`). It is NOT a PMU base. Good `dc2df1e1` vs bad
  `c0013020`; only-in-good bits {0,6,7,8,14,15,18,19,21,26,27,28}. INFERRED:
  in the bad state the final write did not take / engines never came out of
  reset. Which sequence produces each: UNVERIFIED; ranked lead below.
- **Q3 write path** — changed from PRAMIN to BAR1 (b095f88d). Stock binary
  call path: UNVERIFIED (nouveau uses BAR aperture).
- **Q4 address and lifetime** — placement changed to first-fit 256 KiB
  (b095f88d); whether stock re-places after failure: UNVERIFIED.
- **Q5 recovery** — UNVERIFIED; repeated bring-up retry loops observed in
  the wpr=2 failure path (journal shows `first open` repeats).
- **Q6 bad0fbXX** — PRI fault class VERIFIED (same family as 0xbad00100 /
  0xbad00200 measured this session). The low-bit encoding (increment by 3
  across consecutive probes) is UNVERIFIED: measurement — read two adjacent
  undecoded addresses and record both words.
- **Q7 enumeration** — RESOLVED and separate from activation: the device list
  is filled by `NV_ESC_CARD_INFO` (0xc90046c8) at probe via
  `nv_rs_rmapi_node_gpu_add()` (`kernel-open/nvidia/pci_driver.c:212`), not by
  an RM_CONTROL. After `a8c9c650`/`9d5af522` the smoke prints `cuInit: 0 OK`,
  `device count: 1`, `device name: NVIDIA GeForce GTX 970` and 12 attributes.
  In the bad-activation state the GPU is never added, hence cuInit 101 /
  count 0.

### Ranked fix list

1. **`gm107_reset_all_engines` misses the bit 6 / 7 / 21 operations of
   `_nv043608rm`** (row 2). Evidence: the disassembly clears 0x40, 0x80,
   0x200000 and sets 0x40 and 0x200000 on the enable local; our port has no
   constants for those bits; the only-in-good readback bits include 6, 7 and
   21. Cheapest falsifying measurement: re-run the current module
   (`maxwell_devinit=2, maxwell_wpr=1`) twice and check whether `4c4701a1`
   correlates with bits 6/7/21; if yes, port the missing ops (read-only phase
   ended, needs user approval to edit).
2. **0x2a04 mask** — nouveau writes 0xbfffffff, hardware reads
   0x800003ff (row 12). Only relevant after activation succeeds.
3. **CCSR enable ordering / persistence** — enable reads back 1, not
   0x400 and not 0x11000001 (row 11). Existing probes 02a3..02a7 are staged
   in the tree but unrun.

### Cross-check doc

`docs/nouveau-invariants.md` — nvkm rules with file:line (MIT).
