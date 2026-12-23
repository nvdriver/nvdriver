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
| 2 | The bit 6/7/21 operations (`andl ~0x40/0x80/0x200000`, `or 0x40/0x80/0x200000`) are in the **partial-engine branch** (linear path after `_nv017899rm` is-all returns 0 at 7adb25-7adb41, predicates on engines 0xf/0x10/0x11); the all-engines path taken by `_nv017895rm` (is-all → `jne 7addd8`) touches only bits 8 and 12 | nvk-dasm.txt `_nv043608rm` `7adb25` reloc `_nv017899rm`, `7adb3b jne 7addd8`, partial ops `7adc10/7adc2a/7adc4b/7add36/7add50/7add71`; GTX 750 Ti physical capture in tools/check_gpu_mc_reset_binary.py `gm107_oracle` (`w:200:d0012020`, `w:200:d0013120`); relocation-verified `objdump -dr` | same all-engines sequence; partial branch not implemented (not used by first-owner) | **YES (all-engines path)** — candidate 1 was a misread and reverted |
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

1. **Activation gate / entry state (Q1)** — the only remaining explanation for
   `4c4701a1` good `dc2df1e1` vs bad `c0013020`: our reset sequence matches the
   stock all-engines path byte for byte (physical capture `w:200:d0012020`,
   `w:200:d0013120`, `w:200:ffffffff`), so the difference is the hardware state
   `PMC_ENABLE` is in before the reset (devinit/activation). Cheapest
   falsifying measurement: log `PMC_ENABLE` immediately before
   `gm107_reset_all_engines` and after `maxwell_devinit::run` in the same run.
   (The earlier candidate 1, porting the bit 6/7/21 ops, was a misread of the
   partial-engine branch and was reverted before commit.)
2. **0x2a04 mask** — nouveau writes 0xbfffffff, hardware reads
   0x800003ff (row 12). Only relevant after activation succeeds.
3. **CCSR enable ordering / persistence** — enable reads back 1, not
   0x400 and not 0x11000001 (row 11). Existing probes 02a3..02a7 are staged
   in the tree but unrun.

### Cross-check doc

`docs/nouveau-invariants.md` — nvkm rules with file:line (MIT).

## 2026-12-17 — GM204 netlist compose verified on hardware (phase 1)

**Module** `nvidia_rs.ko` sha256 `840783b15b92db7c…` was built from the
committed phase-1 tree and staged as `pr643-modules/nvidia_rs.ko.2026-12-17-1011`,
but the harness copies the *un-suffixed* `pr643-modules/nvidia_rs.ko`, so the
run used the previous staging (the 00:01 build: commits `cf297139`+`7dbbf837`
plus the uncommitted `rmapi_engine.rs` probes — `ramfc_policy.flag_3f9=true`,
the `0x2a04=0xbfffffff` write and the `0x4d58_0590..05a8` diagnostics).
The firmware pack WAS the phase-1 artifact: `gm20x.fw` sha256 `cad66b59…`
(25 records, GM204 netlist `0x1147fb8` added), installed to
`/lib/firmware/nvidia-rs/580.178.04/` after the descriptor-set diff showed the
tree pack is a superset (24 shared records identical; the 6 installed-only
records `0x1153178..0x11531f0` are referenced by no module code). Backup:
`pr643-modules/gm20x.fw.bak-2026-12-17-1014`.

**Run** `runtime_engines=1 vram_limit_mb=3584 maxwell_wpr=1 maxwell_devinit=2`,
`pci_target=0000:06:00.0` (GTX 970, GM204, HAL chip `0x19` per `4c470005`).

**WPR/ACR chain with the GM204 netlist — all pass, no error marks:**
`MAXWELL-STAGE 55 detail=0000a000` (composed 40960 B), `56 detail=00000008`
(primary at 8 MiB), 57 (error) ABSENT, `58 detail=00030004` (FECS boot),
`59 detail=00020004` (GPCCS boot), `60 detail=dc2df1e1` then `00000001` (ACR
descriptor verified), `61 detail=00900100` then `00000001` (WPR1 bounds
verified), `62 detail=00003000`, `63 detail=00040190`, `71=0`, `72=0`
(activation complete). Enumeration passes: `cuInit 0`, 1 device
("NVIDIA GeForce GTX 970", 3136 MiB), 12/12 attributes OK
(`/tmp/opencode/run-970-phase1.log`).

**cuCtxCreate_v2 still hangs** (native-hello killed at 45 s, rc=137). The new
`0x4d58_05xx` diagnostics from the hang window (journal, repeated polls):
- `0592 = 0x000a0002`, `0593 = 0x00000001` — the PBDMA holds the channel's
  RAMFC GPFIFO control word (`+0x4c`) and GP_PUT=1: **the PBDMA did load the
  channel's GPFIFO config** — the "no PBDMA activity" of earlier runs is
  refined to "PBDMA loaded, no fetch advance".
- `0590 = 0x7ffff902` (PBDMA `0x40030`), `0596 = 0x00001fec`,
  `0597 = 0x7cedee59`, `0599 = 0x0000001f` (`0x40140..54`) — undecoded;
  REA against the stock PBDMA register map is the follow-up.
- `05a4 = 0x800dc644`, `05a5 = 0x800dc638` (`0x2680+` ENGINE_CHANNEL_INST):
  engines 5/6 have channels bound; engine 0 (GR) stays `00000000` — the
  run-10/11 picture: GR loads no channel without its golden image (the golden
  is wpr=2-only and its GM200 KEYS refuse the GM204 topology — the recorded
  **phase 2** REA task).

**Verdict**: phase 1 (per-chip GR netlist) is hardware-verified end to end.
The cuCtxCreate stall is unchanged by the netlist; the recorded blocker is the
golden topology KEYS port (phase 2), with the new PBDMA-state words as the
first phase-2 measurements.

## Phase 2 hardware run — 2026-12-18 (wpr=2, module c3891099/b1575559)

Phase 2 (the generic `_nv033211rm` screen-tile builder, shared with gr_init)
passed the full offline gate (2202 tests, validate_all 35/35) and was taken to
the 970 with `maxwell_wpr=2` (`run-970-wpr2c.log`, clean GPU via a VM-cycle
reset — WPR1 state survives vfio unbind/rebind):

- **The wpr=2 chain now runs**: RTOS compose `S55=0x2f000` (matches the
  offline 3-client compose: PMU 0x25b00 @0xa000, FECS 0x4a00, GPCCS 0x3200),
  ACR descriptor verified, WPR1 bounds verified, FECS/GPCCS WPR-header
  statuses LAZY (`00030002`/`00020001`), ACR executed (halted).
- **The ACR fails its final step**: `mailbox0=0xb` (`S33=0x0b`, `S36=0x0b`,
  mailbox1=0). `gp106_acr_verify.rs` knows `0xb` as the stock's "secondary"
  branch (`_nv016938rm` reads MAILBOX1 again, status stays `NV_ERR_GENERIC`).
  The PMU client's WPR-header status stays 1 (COPY): the ACR rejected the
  PMU RTOS bootstrap before copying. Not HWCFG (live note
  `4c4701a6 = 0x400d40c0` — identical to the M40 reference), not the netlist
  (the compose embeds only the shared PMU records), not reset/FBIF state
  (`S62=0x3000`, `S63=0x40190` before the ACR).
- Every later open then takes the already-established path and fails in
  `maxwell_pmu::recover_falcons` (`0x6b=10000000` PMU CPUCTL bit 4 halted,
  `0x5e=10100000` FECS halted, `0x6f=16000010` = fail(0x16, 0x10)) →
  `cuInit: 101` fast. Stage 70/73 never run.

Recorded next REA task: the 580's own WPR-image composer for the RTOS path
(`_nv043236rm` family — our compose is nouveau-modeled, "Not REA-derived as a
whole") and the ACR binary's `0xb` producer. The M40 never exercised this
path to completion on hardware (the M40 wpr=2 runs stopped at the golden
KEYS gate), so there is no known-good GM200 mailbox0=0 trace to diff.

## Phase 2b REA — stock GM204 has NO FECS/GPCCS light-secure records (2026-12-18)

> **SUPERSEDED — CHIP-ATTRIBUTION ERROR (2026-12-19, handoff 1797625535).** This
> section and phases 2c–2e were REA'd off the HAL **0x19** branches, which are
> **GM108**, not GM204: `4c470005 = 0x19` was the 25-record pack count, while the
> 970's chip word is `4c470001 = 0x1b` (Gm204 profile hal_index 0x1b). GM204
> **does** have FECS/GPCCS LS records and stock drives the ACR/LS path on it. The
> sections below remain as historical records of the GM108 paths and the wrong-chip
> hardware runs; the corrected facts are in phase 2f. The netlist our pack carried
> ("GM204", 0x1147fb8, decoded 0x117a8, sha256 85b312fc…) is GM108's.

The ACR mailbox0=0xb blocker dissolved into a stock-parity finding: on GM204 the 580
driver never light-secures FECS/GPCCS at all, so our WPR/ACR/LS construct (wpr=1 or 2)
builds something stock never builds on this chip.

Hardware records for this section (VM-cycle-reset GPU, wpr=1; both runs bound
06:00.0 and produced the identical trail — journal, boot of 2026-12-17 17:18):
- run 04:27, module 39ea22f8 = 862b2fa1 with the cold GR load still armed
  (MAXWELL-STAGE 94 marks a0000001/d7000000/b1fff0a9 in the journal);
- run 04:33, module 2a32f1b6 = 862b2fa1 + the cold-load revert (no stage-94
  marks — the load was skipped; the `bind 0000:06:00.0 failed` lines in
  run-970-golden-wpr1b.log are the post-run restore, not the run's bind);
- shared trail: direct compose S55=0x9000, ACR failed **mailbox0=0xb** (S33=0x0b,
  S36=0x0b, FECS/GPCCS WPR-header statuses LAZY-shaped 0x…02) → probe bring-up
  returned Err(-5); the open path still armed the golden (**S73=1**) and
  `golden_run_gm200::run` **passed STEP_PREPARE** — the phase-2 topology work
  works: status 0x65 (NV_ERR_NOT_SUPPORTED) at **step 3** (474f0001=0x65,
  474f0002=3, fecs_mailbox0=0, gr_status=0x400081);
- so the golden's own failure (step 3) is masked behind the same ACR 0xb that also
  killed the wpr=2 runs; both were symptoms of the LS image being wrong for the
  chip. The A/B also falsifies the cold-GR-load story: the 0xb appears with the
  load armed and with it skipped, so the load order never mattered.

The REA (nv-kernel.o_binary 580.178.04, disasm cache /tmp/opencode/nvk-full.asm):
- `_nv006035rm` (PMU HAL setter, 0xc89b50): the +0x318 PMU-LS bundle getter installs
  only for HAL chip words 0x1a/0x1b/0x1c (c8a46e → `_nv052096rm`); GM204's path
  (c8ab08) installs `_nv052093rm` = `xor eax,eax; ret` (NULL); the +0x378 signature
  getter is guarded by bits 26,27 only (c8a52f). Stock: **no PMU LS RTOS on GM204**.
- `_nv005875rm` (FECS LS setter, 0xc19dd0): GM204 (0x19) takes the bt{24,25} branch
  (c19e08 → c1a040) and installs `+0xb8 = _nv027449rm`, `+0xc0 = _nv027439rm` — both
  `xor eax,eax; ret` (NULL; verified in the object at 0xc1c0e0/0xc1c0f0); GM200 (0x1a)
  instead gets `+0xb8 = _nv027445rm`, `+0xc0 = _nv027459rm` (real record getters,
  0x11040/0x110c0). Stock: **no FECS LS records on GM204**.
- Consequence: stock GM204 loads FECS/GPCCS **non-secure** — the falcons run unlocked,
  the driver DMAs their ucode directly (no ACR bootstrap, no WPR, no signatures), the
  same model nouveau uses for GM204. `maxwell_wpr` must be 0 on GM204 for stock parity.

Correct GM204 stock-parity path (next implementation):
1. `maxwell_devinit=2` (VBIOS POST) — already works.
2. Direct (non-LS) FECS/GPCCS load — see the REA below (2026-12-19) for the exact
   stock loader chain; the ucode comes from the GM204 netlist
   (`Images::from_selected` slot 1: regions 0/1 FECS data/inst, 2/3 GPCCS).
3. GR setup + golden via FECS methods (the phase-2 flow: per-chip netlist, generic
   tile map, STEP_PREPARE passes) with the golden context in plain VRAM.
4. GR channels then load (the original cuCtxCreate hang's root cause was GR loading
   no channel without its golden — ENGINE_CHANNEL_INST(0)=0).

The wpr/ACR experiments on GM204 (wpr=1 and 2, compose verified byte-exact, ACR
0xb on both) are documented above and remain valid as *GM200-path* verification; on
GM204 they should be off (`maxwell_wpr=0`) for stock parity.

## Phase 2c REA — the stock non-LS falcon load chain and the ACR gate (2026-12-19)

Disassembly: nv-kernel.o_binary 580.178.04, cache /tmp/opencode/nvk-full.asm
(.text only; function names survive as relocations). Confirms the non-LS path
before writing it:

**Image attach** — `_nv033232rm` (GR init) calls `_nv033231rm` (0x6346b0): reads
0x40960c, selects the netlist catalog and fetches regions through `_nv032983rm`
(ids 0xf, 0x12, 0x3d, 0x3e, …), then fills the FECS RM object: +1c8 = netlist
slot, +1d0 = instruction image, +1d8 = size rounded to 4, +1dc = exact bytes,
+1e0/+1e8 = DMEM data pointer/size (GPCCS block at +1f8). (This is the
`original033231` our `gr_images.rs` already borrows the view types from.)

**FECS ops table** — `_nv005875rm` (0xc19dd0) fills the falcon descriptor per
chip. Slot **+70 = `_nv027634rm`, installed unconditionally for every chip** —
the direct loader. Slots +b8/+c0 (the light-secure record getters) install real
functions only when the chip word is 0x1a (GM200); GM204 (0x19) takes the
c1a040 branch and installs the NULL stubs (already in the 2b section).

**The direct FECS load+start chain** (all register writes from the disasm):
- `_nv027631rm` (0x62b9d0): `0x409a3c = rd | 0xc0` — the FECS falcon2 reset
  bits, then tail-calls the loader chain.
- `_nv027634rm` (0x629e80): writes `0x40910c = 0` (FECS+10c), reads the
  Graphics+1368 vtable slot, tail-calls `_nv027341rm`.
- `_nv027341rm` (0x629ed0): DMEM first — `0x4091c0 = 0x1000000` (port ctrl,
  bit 24), then the DMEM words from obj+1e0 (count obj+1e8 >> 2) written to
  `0x4091c4`, running byte sum kept in obj+1f4. Then IMEM — `0x409180 =
  0x1000000`, `0x409188 = 0` (256-byte line index), then the instruction words
  from obj+1d0 (count obj+1d8 >> 2) written to `0x409184`, bumping `0x409188`
  (16-bit) at every 64-word (256-byte) boundary. Then IMEM zero-fill: bound =
  min(((0x409620 & 0xff) << 8), align256(loaded) + 0x200); every remaining line
  gets 0 via 0x409184 with the same 0x409188 line bumps. Then the obj+70 hook
  (the boot-descriptor/OS bootstrap slot) and finally **`0x409100 = 2`**
  (CPUCTL START). No BOOTVEC write anywhere in the chain.
- `_nv027638rm` (0x62b8e0): standalone `0x409100 = 2` (start without load).
- `_nv027611rm` (0x62b4c0): the FECS mailbox method sender — reads
  0x409804/0x409818, writes 0x409a20, methods 0x80000002/0x80000003 (already
  modeled in `gr_fecs_start.rs`).

**GPCCS** — `_nv027632rm` (0x62bb00): writes `0x40c10c = 0`, then
`_nv027553rm` computes the GPCCS falcon base pair (0x40c000, 0x40c400; or
driver-state +0x1858 adjusted by +0xc000/+0xc400) into the caller's struct;
`_nv027637rm` starts GPCCS with `0x40c100 = 2` (its 0x650-state ∈ {2,3} branch
takes the +5d8 hook). So GPCCS lives at 0x40c000 on this stack, not 0x41a000
(the GV100 value in `falcon_ls_start.rs`, which is the *LS* counterpart of this
path and does not apply to GM204).

**ACR support gate: chip, not fuse.** `_nv016915rm` (0xc9a1b0) is `mov $0x56,
%eax; ret` — the GM10x OBJACR-construct HAL slot returning
NV_ERR_NOT_SUPPORTED, with no register reads at all; `_nv016827rm` (0x154e0)
and the whole `_nv0167xx/_nv0168xx/_nv0169xx` family are per-chip table slots
returning .rodata name pointers or constants. The LS plumbing in `_nv005875rm`
/ `_nv006035rm` branches purely on chip feature bits (0x1a/0x1b/0x1c; GM204's
0x19 takes the NULL paths; the +378 signature getter on bits 26/27). No fuse
register (0x21xxxx block) is read anywhere in these setters: the gate is the
per-chip HAL table selection. On GM204 the ACR object constructs but has no LS
records to authenticate — the observed mailbox0=0xb.

**Consequence for implementation**: the GM204 direct loader to write is the
+70 chain — falcon2 reset (`0x409a3c |= 0xc0`, and the GPCCS counterpart off
the 0x40c000 base pair), `FECS+10c = 0`, DMEM through 0x4091c0/0x4091c4, IMEM
through 0x409180/0x409184 with 0x409188 line bumps, IMEM zero-fill to the
0x409620-derived bound, boot descriptor via the obj+70 hook slot, then CPUCTL
`0x409100 = 2`. GPCCS: `0x40c10c = 0`, base pair 0x40c000/0x40c400, same port
offsets, start `0x40c100 = 2`.

## Phase 2d REA — the obj+70 hook resolved; GPCCS has no driver-side loader (2026-12-19)

Corrections to the 2c sketch above, from the full instruction-level trace (all
addresses are 580.178.04 `nv-kernel.o_binary`):

* **The obj+70 boot hook is two register writes, not a boot descriptor.**
  `_nv005875rm` installs `+0x70 = _nv027634rm` (c19dfb, 32S) on the default
  path — and GM204 takes that path (`bt{24,25}` branch c19e08→c1a040 changes
  `+0x78/+0x80/+0x88`, never `+0x70`). `_nv027634rm` (0x629e80) = the
  Graphics+0x1368 call then `0x40910c = 0` (its `jmp` at 629ecb carries a
  `__x86_indirect_thunk_rax` relocation — it tail-calls the register-write
  method, not `_nv027341rm` as 2c sketched). Graphics+0x1368 is installed by
  `_nv005889rm` c0658a for chips 0x18..0x1f (bit-index guard c06562: chip&0x1f
  against 0xff000000) as **`_nv031679rm`** (0x64b730) = `write(0x409840 +
  4*edx, ecx)` — the method-argument writer. The hook call passes (0,
  0xffffffff), so the hook = **`0x409840 = 0xffffffff` then `0x40910c = 0`**.
  The `_nv020152rm` writers of +0x1368 (2047f7/209937) target a different
  object (its own `rdx` argument, not `_nv000333rm`'s result) and are
  irrelevant here.
* **The GM204 FECS ops table** (`_nv005875rm`, bt{24,25} branch c1a040):
  `+0x70 = _nv027634rm` (hook), `+0x78 = _nv027635rm` (c19830, `mov $0x56;
  ret` — NOT_SUPPORTED: no start-without-load), `+0x80 = _nv027341rm`
  (c1a04f — the direct image writer), `+0x88 = _nv027612rm` (c19840, bare
  `ret` — the ops-level mailbox sender is disabled; `_nv027611rm` remains
  callable and writes `0x409804 = cmd; 0x409818 = 0`), then `+0x90 =
  _nv027352rm`, `+0x98 = _nv027397rm`/0. No `_nv027631rm` on this path — the
  falcon2 reset (`0x409a3c = (rd & 0xffffff00) | 0xc0`, 62b9e4..62ba19) comes
  from the generic falcon-enable helper.
* **`_nv027341rm` detail** (0x629ed0): capacity read `0x409620` low byte
  (629f56 `movzbl`); DMEM ctrl `0x4091c0 = 0x1000000` then words to
  `0x4091c4` (obj+1e0, count obj+1e8>>2); IMEM ctrl `0x409180 = 0x1000000`,
  `0x409188 = 0`, words to `0x409184` (obj+1d0, count obj+1d8>>2), line bump
  (16-bit `movzwl %r14w`) after every 64th word (62a040 `and $0x3f`); the
  byte sums obj+1f0/obj+1f4 feed only the RM debug print `_nv047869rm`
  (guarded by driver debug flags +0x90e/+0x4de2). Zero-fill bound =
  `min((0x409620 & 0xff) << 8, (loaded & !0xff) + 0x200)` (62a0bc..62a0cd,
  `cmova` picks the smaller); the fill bumps at 256-byte offsets only
  (`test %r15b`). Empty image → 62a1d0: bound = min(capacity, 0x200), offset
  0 never bumps. Then hook, then `0x409100 = 2`. **No BOOTVEC.**
* **GPCCS: the driver never writes a GPCCS image.** There is no `0x40c1xx`
  IMEM/DMEM port write anywhere in the object (the FECS ports `0x4091xx` are
  hardcoded in `_nv027341rm`). `_nv027553rm` (0x62bb50) only returns the base
  pair (`0x40c000`/`0x40c400`, or driver-state +0x1858 + 0xc000/0xc400);
  `_nv027632rm` = the +0x1368 deferred call then `0x40c10c = 0`;
  `_nv027637rm` (0x62bbb0) starts GPCCS: plain `0x40c100 = 2` outside the
  loaded state {2,3}, which instead takes the object +0x5d8 hook and writes
  `0x40ca68 = 0x11`. **FECS loads GPCCS** (its +1f8 image block from
  `_nv033231rm` is consumed by FECS, not by the driver).

Implementation: `gr_fecs_direct::fecs_direct_load` reproduces the exact
sequence (capacity → DMEM → IMEM with line bumps → zero-fill →
`0x409840 = 0xffffffff` → `0x40910c = 0` → `0x409100 = 2`; the driver-side
falcon2 reset was dropped after the wpr0b evidence, see 2e), wired into
`golden_run_gm200::run` after `init_gpc_mmu` and before `create_golden`, fed
by `LegacyGolden::GoldenFeed` (the GM204 netlist slot-1 FECS view alongside
the replay lists; `adapter_start::gm200_netlist_feed`). GPCCS helpers
(`gpccs_clear_alias`, `gpccs_start_loaded`) are implemented but not wired:
M3 must first observe whether FECS made GPCCS resident before any start.
Gate: 2192 lib tests, `validate_all` green, stack 1016.

## Phase 2e hardware runs — the wpr=0 direct load (2026-12-19/20)

Two runs with the M2 loader, stock-parity `maxwell_wpr=0`, GPU reset via a
`llama-vm` start/stop cycle before each:

* **wpr0a** (module cc30a84d, log `run-970-wpr0a.log`): 06:00.0 bound, **no
  ACR stages at all** (2c/2e verified — M0's gate works), MAXWELL-STAGE 73=1
  (the GM204 feed built and decoded). Golden still fails
  `474f0001 = 0x65` (TIMEOUT) at **step 3** (fecs_bind) with
  `fecs_mailbox0 = 0`, `gr_status = 0x400081`; `cuInit` returns 101.
* **wpr0b** (module b757edc5, log `run-970-wpr0b.log`, adds the post-load
  probes `474f0010..17` — FECS CPUCTL, `0x409800`, `0x409804`, capacity,
  HWCFG, falcon2 reset, GPCCS CPUCTL/alias): same `0x65` at step 3. Probes:
  `0x409620 = 0x1460` (capacity byte 0x60 → 96 lines = 24 KiB IMEM), HWCFG
  `0x409108 = 0x20202060` (sane — the main FECS block is clocked and
  accessible), but `0x409100/0x409800/0x409804 = 0` and **`0x409a3c =
  0xbadf5040`, `0x40c100 = 0x40c10c = 0xbadf1100`** — the falcon2 reset
  register and the whole GPCCS block read the `0xbadf****` PRI-fault
  pattern (falcon not selected/enabled, per the nv-uefi-unlocker evidence).

Diagnosis: our loader reproduced `_nv027631rm`'s falcon2 reset before the
image write — but that reset is **not in GM204's stock ops path** (2d: no
`_nv027631rm` reference on the bt{24,25} branch), and on hardware the
read-modify-write touches a PRI-faulting register: `0x409a3c` reads
`0xbadf5040`, we write `0xbadf50c0` back, and the CPU ends held in reset
(`CPUCTL = 0` in the probes, GPCCS alias faulting). Fix: drop
`fecs2_reset` from `fecs_direct_load` (commit "gm204: drop the falcon2
reset from the direct load") — stock GM204 is hook → load → start. Keys REA
(`docs/gm204-keys-rea.md`): the +0x420 KEYS accessors (0x17/0x1c/0x1e) have
no stock values on any chip — the accessor family is dead code with zero
relocations in 580.178.04, and stock derives GR floorsweep topology from
live registers (`_nv033147rm` per-GPC records at grObj+0x570), so the `4/2/2`
litter values in `golden_run_gm200.rs` remain guesses, flagged as such.

## Phase 2f — chip-attribution correction: the 970 is HAL 0x1b (2026-12-19)

Scottcjn's #615 comment (2026-12-18 20:05 UTC) flagged the chip error; verified
locally end-to-end the same day:

1. **Journal (hardware):** `4c470001 = 0x1b` is `profile.hal_index` (the chip);
   `4c470005 = 0x19` is `loaded.pack().len()` = the 25-record pack count. The
   2b REA keyed on the latter.
2. **Profile table** (`legacy_hal_data.rs`): Gm107=0x18, Gm108=0x19, Gm200=0x1a,
   **Gm204=0x1b**, Gm206=0x1c, GP100=0x1d — the tree always said 0x1b.
3. **Getter routing (580.178.04, relocs from raw `.rela.*`):**
   `_nv005889rm` netlist getters — `cmp $0x1b` at c06710 → `_nv032806rm`
   (reloc c0671c) → `_nv029066rm+0x1050`; the 0x19 branch → `_nv032805rm`
   (reloc c06376) → `_nv029066rm+0x1038`. `_nv005875rm` FECS — `cmp $0x1b` at
   c19ea5 → `+0xa8 = _nv027424rm` (reloc c19eb5) → `_nv029066rm+0x1890`; the
   `cmp $0x1a` branch (c19ec9) → GM200's; the NULL stubs install at c1a069 for
   the OTHER chips (0x19 among them) — not for 0x1b. `_nv005879rm` GPCCS —
   `cmp $0x1b` at c1cc0e → `+0xb8 = _nv029686rm` (reloc c1cc1e) →
   `_nv029066rm+0x2a48`. `_nv006035rm` PMU — mask `0x1c000000` (bits 26/27/28 =
   0x1a/0x1b/0x1c) → `+0x318 = _nv052096rm`, so 0x1b gets the PMU LS bundle.
   `_nv005875rm` bt{24,25} (chips 0x18/0x19) → `+0x78 = c19830`,
   `+0x80 = _nv027341rm`; the else path (incl. 0x1b) → `+0x78 = _nv027638rm`,
   `+0x80 = _nv027343rm` — the direct loader we ported is GM107/GM108's.
   `_nv005888rm` tile-map — bt{24,25} → `_nv033211rm`; else (incl. 0x1b) →
   `_nv033212rm` (fixed tables when full, generic fallback for the 970's
   13-TPC layout — algorithm unchanged, dispatch doc corrected).
4. **Records (note: tool/doc addresses are +0x100000 vs the object's vaddrs —
   `extract_gv100_firmware.py` maps `.rodata` at 0x111d660; actual
   `_nv029066rm` vaddr base is 0x1046f80):**
   - GM108 netlist `0x1147fb8`: decoded **0x117a8**, stored 0x68da — exactly
     what our pack carried (test pin sha f8c2627a… unchanged).
   - **GM204 netlist `0x1147fd0`: decoded 0x121c0, stored 0x6c70** — was absent.
   - **GM204 FECS LS sig `0x1148810`** and **GPCCS LS sig `0x11499c8`**: 192 B
     raw records, same shape as GM200's — were absent.
5. **Pack rebuilt** (commit "gm20x.fw: add the GM204 (0x1b) records"): 28
   records, 235,328 bytes, sha256 4dc232a4…; the 25 originals keep their
   indices; the 0x1147fb8/0x11482b8 records verify byte-identical. Installed
   to `/lib/firmware/nvidia-rs/580.178.04/gm20x.fw` (backup:
   `pr643-modules/gm20x.fw.bak-pre-gm204-2026-12-19`).

**Code restored (commit "gm204: restore the LS/ACR path on the corrected chip"):**
`pmu_rtos_chip` includes Gm204 (PMU-LS bundle per `_nv006035rm` bits 26/27/28);
`golden_chip` now arms GM204 only at wpr=2 (the LS path — the any-wpr arming
served the retired non-LS experiment); `fecs_direct_load` has no live caller
(`_nv027341rm` is the GM107/GM108 loader; the 0x1b chain `_nv027638rm`/
`_nv027343rm` is R2). The `maxwell_wpr != 0` refusal stays as a genuine-failure
guard for all gen2 chips. **The wpr0a/wpr0b runs and the wpr=1/2 ACR 0xb runs
are GM108-image data, not a GM204 baseline** — ACR must be re-measured with
the corrected pack before any conclusion; it may still fail 0xb for a genuine
GM204 reason. The KEYS REA (`docs/gm204-keys-rea.md`) is likewise 0x19-based;
its chip-independent findings (dead accessors, runtime topology) need an 0x1b
re-trace (R2).

## Phase 2g — first 0x1b RTOS ACR attempt: mailbox0=0x1, falcon never halted, GPU bus dead → host freeze (2026-12-19 16:07)

After the GM204 selection flip (4f9b552f) and the `maxwell_wpr::prepare`
chip check corrected to `pmu_rtos_chip` (the old guard still excluded GM204 and
rejected wpr=2 at STAGE 0x39 detail=7 in the 16:02 run), a wpr=2 run on the
970 finally composed the PMU-RTOS image and let the ACR execute it. Evidence
from `journalctl -b -1` (the boot that froze; its /tmp log is gone):

- Compose: STAGE 55 (`0x37`) detail `00030000`, STAGE 56 (`0x38`) primary>>16
  = 8 (`primary=0x80000`, shadow `0x40000`); descriptor check ok (STAGE 60
  `0x3c` = 1), Falcon reset STAGE 62 (`0x3e`) = `0x3000` ok, FBIF STAGE 63
  (`0x3f`) = `040190` (ctl 0x190, t0 4, dmactl 0).
- After the ACR: STAGE 61 (`0x3d`) marks `00900100` (EXCI) and `1` (WPR1
  bounds match); WPR header status reads STAGE 0x3a/0x3b/0x5b = `ffffffff`;
  **`4c470006 = 0x00000001`** (ACR mailbox0 = **1**, was `0xb` on the GM108
  image), S33=1, S34=0 (mailbox1), S35=0 (CPUCTL), **S36=80000000** (ACR
  failed and the Falcon never halted).
- The PCIe root port `0000:00:1b.4` then logged AER `CmpltTO` (Uncorrectable
  Non-Fatal) and repeated correctable errors from `0000:06:00.0`.
- A later open on the same boot saw `4c470175=ffffffff`,
  `4c470180..4c470188=ffffffff` (PBUS/window test words; they were 5a5a1234
  before), then `4c470192/193=dc2df1e1`, STAGE 30, `4c470003=0010a000`,
  STAGE 31/32, `4c470197=124020a1`, `4c470198=124a1002`, **STAGE 60
  detail=dc2df1e1** and the host hard-froze (kernel log ends, no oops), ~26
  min before the user's reboot.

Freeze cause: the 16:07 hardware run itself — the composed PMU-RTOS image's ACR
left the GPU unresponsive on PCIe (mailbox0=1, no halt, `ffffffff` register
reads, AER completion timeouts), and the next bring-up on the dead device hung
the machine. Post-reboot (16:34) the host is golden again (llama-vm running,
970 on vfio-pci, 3060 on nvidia_rs, `/health` ok). **Do not re-run until the
module fails closed on `0xffffffff` identity reads and refuses a second
bring-up after a failed ACR in the same boot**; a VM-cycle (vfio-pci) reset is
required to recover the card after an ACR failure.

## Phase 2h — REA of the stock 0x1b ACR path and the stock-bootloader fix (2026-12-19)

Read-only REA of `nv-kernel.o_binary` (580.178.04) resolved why the direct
IMEM/DMEM upload produced mailbox0=1 and no halt. The stock GM204 ACR does not
execute the signed image directly: it copies the image to framebuffer, writes
a 0x54-byte boot descriptor to PMU DMEM, uploads the GM20x PMU HS bootloader
to IMEM, and starts the PMU; the bootloader loads the ACR image.

- **Type select (`_nv016931rm`).** With `OBJACR+0x37f = 0` (the default;
  `RMAcrExecuteOnSec2` is unset), `+0x388 = 0`, `+0x391 = 0`, the type is 0
  when `byte[gpu+0x4de4] = 0` (dGPU), else 3. The GM20x ACR bundle has no
  type-3 records, so a discrete 970 takes type 0.
- **Record selection (`_nv016905rm`).** Type 0 first asks the image bundle
  `[OBJACR+0x1e0]` (= `_nv016827rm` -> 0x11432b8) for the production/debug
  tags 0x26/0x24 and 0x1a/0x19. That bundle has neither, so the lookup falls
  back to tags **0x23** (ACR image, decoded 12032 bytes) and **0x18** (36-byte
  layout `[0,0x100,0x1800,0xf00,1,0x100,0x1700,1,0]`) — exactly the records
  our pack already used. The signature bundle `[OBJACR+0x1e8]` (0x1143248)
  supplies tags 0x3d/0x39 (16-byte signatures), 0x3b (patch offset 0x2610)
  and 0x3a. This resolves the earlier 0x26/0x1a tag discrepancy: it is a
  fallback, not a different bundle.
- **Descriptor (`_nv016741rm`).** The 0x54 bytes are `+0x20 = 1`;
  `+0x24/+0x28` = mapped image DMA address (low/high); `+0x2c = layout[0]`,
  `+0x30 = layout[1]`, `+0x34 = layout[5]`, `+0x38 = layout[6]`;
  `+0x40 = image address + layout[2]`; `+0x48 = layout[3]`; the rest zero.
  The launcher `_nv052043rm` (PMU+0x2e0) is called with `ecx=1, r8d=2,
  r9d=1, arg7=1, arg8=1, arg9=type=0, arg10=image buffer, arg11=0`. For
  `arg7 = 1` it skips the `_nv052291rm` block (`0x10a10c &= ~1` and the
  `0x10ae24 |= 0x80` write), but it always calls `_nv052272rm` first: PMU
  address-space bind (`ITFEN |= 1`, `DEBUG1 |= 0x10000`,
  `0x10a054 (falcon+0x54) = 0x40000000 | phys>>12`, then the GM200 bind wait at
  0x10a200 = 0x30e / 0x10a20c bit 1, ack 1/2 at 0x10a058).
- **Loader.** The bootloader comes from bundle **0x1143330**
  (`_nv052064rm`, GM20x PMU HS): tag 0x12 (24-byte metadata
  `[0x100,0,0,0x200,0x200,0x100]`; entry 0x100, upload 0x200 bytes) and tag
  0x23 (768-byte code). The loader is written to IMEM at
  `((HWCFG & 0x1ff) - (bytes>>8)) << 8`, line tag = entry, then
  `BOOTVEC = entry<<8`, `CPUCTL |= STARTCPU`.
- **Verifier (`_nv016730rm`).** After the launch stock reads PMU mailbox0
  (0x10a040); zero is success, anything else becomes failure 0xffff. The old
  direct path never involved the bootloader and read mailbox0=1 with
  CPUCTL=0 (never halted), which matches a boot that never started the stock
  way.

The fix is in `run_legacy_acr_hs_falcon` (`adapter_start.rs`), gated to
`ChipId::Gm204`, `falcon_base = 0x10a000`, `wpr = Some(..)`; every other
chip/mode keeps the old path:

- The full 9-word layout from tag 0x18 is passed to `patch_wpr` (was zeros
  for words 4..8); the signature patch at absolute tag-0x3b offset is
  unchanged.
- Unpack bundle 0x1143330 tags 0x12/0x23 into scratch; round the image up to
  0x100 and zero-pad it with `black_box(0)` (avoids the forbidden memset);
  write it to framebuffer at **0x3d000**, just below the WPR shadow at
  0x40000 (0x2f00 bytes, ends 0x3ff00). Identity physical address.
- Build the 0x54 descriptor with `+0x20=1`, image base at `+0x24/+0x28`,
  layout words at `+0x2c/+0x30/+0x34/+0x38`, `+0x40 = base + layout[2]`,
  `+0x48 = layout[3]`.
- Perform the `_nv052272rm` bind against the PMU memory page at 0xc0000
  (`maxwell_pmu::start` later zeroes and re-binds the same base), with a
  bounded 100000-iteration bind wait; a timeout fails closed.
- Write the descriptor to PMU DMEM offset 0, upload the bootloader to IMEM,
  set `BOOTVEC = entry<<8`, start CPUCTL, poll HALTED, write IRQSCLR 0x10 on
  halt, and return the mailbox/CPUCTL result as before. The guards and the
  per-GPU ACR failure latch are untouched.

Offline verification: `make modules` succeeds, `tools/check_kernel_module.py`
passes (`largest_stack 1016`, no memcpy/memset/memmove calls), and
`cargo test --offline -p nv-rs-core --lib` with the installed gm20x.fw gives
2192 passed, 0 failed, 158 ignored.

Not yet measured on hardware. The remaining assumptions are explicit: the
970 is a dGPU (`byte[gpu+0x4de4] = 0`), the bind handshake completes in the
same state stock calls it, and the GM204 PMU clock (540 MHz in
`maxwell_pmu`) is still unverified. The next run is a VM-cycled card with
`maxwell_wpr=2`, and the 16:07 failure means a failed ACR must be recovered
by vfio-pci reset, not by a second bring-up.

### Phase 2h addendum — PMU LS bootstrap contract and the prepare experiment (2026-12-20)

Full REA in `analysis/closed-driver-580/pmu-ls-bootstrap-contract.md` (recursive-descent
disassembly via `fuc5_cfg.py`). The ACR succeeds end-to-end (descriptor at DMEM 0
byte-identical, WPR statuses 4/4/6), and the host-side stub+descriptor placement was added
(commit `13410a37`). Two further static results pin the remaining gap:

- **Boot stub operand decode** (image[0..0x200] at IMEM 0x5e00): `$xcbase`/`$xdbase` are the
  descriptor code/data bases >>8; `xdld` ext_offset counts 0..data_size from `$xdbase<<8`
  (the 0x60000 constant sits in SRC2 only as the size field, (0x60000+off)>>16 = 6 → 256 B
  pages). So the stub's data source is FB `data_base` — correct pointers. But at INIT timeout
  DMEM 0..0x60 reads all-zero while `.data[0] = 0xfe000ad0`: **the stub's data copy does not
  land .data at DMEM 0 in our flow** (descriptor present post-ACR, gone at timeout).
  **Correction (18:50 run)**: the descriptor's `data_offset` is relative to the app start
  (image+0x200), so the true `.data` slice begins at image file 0x1c300 and `.data[0] = 0`;
  timeout DMEM 0 reads are then consistent with a successful stub data copy, and the
  "copy does not land" conclusion above is withdrawn.
- **RTOS walker** (IMEM 0x1168): per code page, `vtlb`; pages with PTE flag bits 24-25 set
  (loader-owned, as created by the stub's `xcld`) are skipped; other pages go through
  `lcall 0xcae`, which returns nonzero iff **DMEM 0xf44 != 0** → walker returns −1 → main
  exits. With a correct .data copy 0xf44 = 0 and the walker takes its remap path instead.

Experiment (commit `35207a83`): `pmu_gm200::acr_prepare` — the ACR app's register prepare
(8× FBIF 0xe6c field RMWs; 0x298/0x280..0x294/0xe70 writes; SCTL 0x4000→0x7021 + bit-14
readback; 0x174 DMEM page mask 0x009f009f + readback; CPUCTL 0→0x40; 0x260=0x1ff; caller
0x280/0x284 rewrites) — re-applied host-side before `maxwell_pmu::start`, fake-IO trace tests
included. Cold run 18:40 (module `2026-12-20-1834`): prepare succeeded (stage 253=1, SCTL
bit 14 read back set), PMU Load OK/state 2, CPUCTL 0x40 running post-load — then the same
INIT timeout (stage 111=0x05500000, head/tail 0, DMEM 0 zeroed, 0x1408=0303 / 0x15fc=ff
unchanged). Re-applying the prepare changes nothing, as expected if the ACR already ran it
and the missing piece is the stub's `xcld`/`xdld` execution under the host-bound address
space (vTLB/FBIF window state), not the register values. The PMU contract is **not** complete:
neither the stub's copies nor RTOS INIT have been observed.


### Phase 2h addendum — fuse word fix: PMU RTOS starts, first channel submit stalls (2026-12-20 19:05)

Static REA of the RTOS init chain (`0x290c`, ~35 checked subsystem calls; any nonzero return
goes straight to `exit`) isolated the halt at IMEM `0x316e`: it compares
`extr(args.flags, bit 2)` against the fuse byte from `0x3201` and exits on mismatch — and
`0x3201` itself exits unless BAR0 `0x1373a0` bit 3 (JTAG) is set. Our host always passed
`flags` bit 2 = 0 (`StartIo::fuse_slot_150` returned `(NOT_SUPPORTED, false)`; `boot()` sets
bit 2 only when that returns OK && fused). Stock `_nv028946rm` (0x58db30) decoded: with
GPU+0x92b (broken/zero-FB property) clear, it reads 0x1373a0 and 0x21c04 and returns
`byte = (0x21c04 bit0 == 0)`, status propagated.

Fix (commit `1b55e710`): `StartIo::fuse_slot_150` implements exactly that (marks 0xff/0xfe
log the two words). Cold run 19:05 (module `2026-12-20-1901`): 0x21c04 = 0 → fused byte 1 →
args.flags bit 2 set; 0x1373a0 = 0x0a (bit 3 set). **The PMU RTOS now boots**: INIT posted
(stage 106 = 0x973c9700), region/FECS/GPCCS bootstrap replies all OK (stages 100/101/102),
FECS/GPCCS alias-started, FECS answered the main-context size query (stage 108 = 0x44700),
and nvidia-smi ran extensively with status-0 controls/allocs.

Remaining failure is downstream, in CUDA context/channel creation: `cu_smoke` (python3)
loops `RM_CONTROL cmd=0x20801702 size=4 p0=0xffffffff` once per second until the harness
timeout kills it (rc=137). That control is libcuda's interrupt-service poll —
`service_all_interrupts()` runs (INTR0 bit 28 pending at first poll, cleared by servicing;
runlist submit = 0x00500008), but channel progress freezes: USERD GP_PUT = 0x19 / GP_GET = 1
constant across polls, and PFIFO enable registers 0x2208/0x220c/0x2210/0x40104 read the
`0xbad00200` guard sentinel. GPFIFO VA walks succeed (notes 0x4d5802c0..). This is the
golden-channel/runlist bring-up territory (R5 step 7; pending upstream fixes R3 #1184/#1185/
#1613), not the PMU bootstrap. The PMU contract is now observed end-to-end (stub copies,
walker, init chain, INIT post); it is still not called complete for the channel path.

### Phase 2h addendum — R3 backport landed, channel stall unchanged (2026-12-20 19:19)

Backported from master onto `gm204-on-pr858` (cherry-picks verified not ancestors):
#1184 `cd5598d2` → `535636de` (Maxwell TLB invalidate waits PRI_FIFO_SPACE, then polls
0x100c80 bit15 SET; local duplicate const replaced by upstream
`MMU_CTRL_PRI_FIFO_EMPTY`), #1185 `95f867ad` → `c4f089ed` (GM10x/GM20x VA spaces 40-bit;
upstream `mirrored_flag_removed_in_620_profiles` test dropped — 620-profile FLAG_MIRRORED
behavior absent here; all other vaspace tests pass), #1613 `282595ed` → `1f72e913`
(channel handle 0 = device default space, 40-bit limit; only `address_limits` field taken
from TestEngine, `huge_pages: false` fix for this branch's VideoRegion). Targeted tests:
vaspace 13/13, channel_limit, channel 181/181. `make modules` + check_kernel_module pass
(stack 1016).

Cold run 19:19 (module `2026-12-20-1913`, sha256 2fb4f748…): PMU path identical and green
(prepare 253=1, fuse marks 254=0/255=0x0a, INIT 106=0x973c9700, replies 100/101/102 OK,
FECS size 108=0x44700). cu_smoke still loops `0x20801702` (44 polls) and is killed rc=137;
service diagnostics unchanged: GP_PUT (userd+0x8c) = 0x19, GP_GET (userd+0x88) = 1 frozen;
PFIFO enable regs 0x2208/0x220c/0x2210/0x40104 still read the `0xbad00200` guard sentinel.
R3 fixes are correct to carry but do not move the channel stall; the remaining blocker is
golden channel/runlist bring-up (R5 step 7), with the sentinel reads suggesting the BAR0
guard is not serving the PFIFO enable window on GM204.

### Phase 2h addendum — cuCtxCreate stall audit and pr1623-parity probes, all negative; bundle-CB VA divergence isolated (2026-12-22)

`analysis/closed-driver-580/gm204-cuctx-stall-audit.md` (commit `abeb4d3b`) restated the
stall as axioms vs unproven candidates (A–G) with three discriminators. The PMU path stays
green throughout (INIT, FECS/GPCCS bootstrap, FECS size query); `cu_smoke` still stalls in
libcuda's `RM_CONTROL 0x20801702` poll with `CU SMOKE rc=124` on every run below.

Parity probes toward pr1623 (each its own cold run, rc=124): privilege bit on tree PTEs
(`503bb9b3`, module 1653); Maxwell `set_page_directory` v1 PDB word, no slot-0 copy/+0x2a0
writes (`ac10b7f9`, 1702); no 2 MiB promotion on Maxwell MMU v1 (`bf8246de`, 1709); skip
subcontext table writes on MMU v1 (`fc96aeee`, 1714); don't set RAMFC +0xac bit16 at promote
(`1e9f64d8`, 1719); skip promote `main_va` remap (`74bcea61`, 1726); drop semaphore overlay
maps in `bind_channel` (`1b8211a3`, 1735). None moves the stall.

Discriminator 1 (audit): full FE `ctxsw_reset` (`_nv031734rm` sequence) at promote instead
of creation-only (`51d8147a`, 1742) — negative; FE_CTXSW_USER_STATE (0x404170) still reads 0
in every libcuda poll.

Bundle-CB VA divergence (this branch's creation uses per-copy dynamic VAs; pr1623 uses fixed
VAs so creation VA == runtime VA): post-golden-create regs are correct in golden space
(0x408004/0x418e24 = 0x00040450, sizes 0x408008/0x418e28 = 0x80000030; golden step 7 OK) and
the template carries the size word 0x80000030 (first offset 0x908, count 5) (`2887f7a3`, 1749).
Probe 3 (`1d1a4d61`, 1755): slot image == template (size @0x908 ×5, base word 0x00040450
@0x904), and promote now re-programs the bundle-CB regs with runtime values
(0x01180100/0x80000030) — they survive into the stall poll, FE starts fetching bundles
(FE_BUNDLE_ADDR 0 → 0x1e100), but FE_CTXSW_USER_STATE remains 0, METHOD_ADDR latch stays
0x0085b1c0, no exceptions. Leading hypothesis: timing — FECS load of the slot ctx (async,
after promote) resets FE state / CB regs, so host-side fixes at promote cannot engage FE;
the test channel works because the golden ctx stays resident. Next probe: one-shot
`ctxsw_reset` in the stall poll itself (post-load), notes 0x4d58_0bf5/0bf6/0bf8, plus
post-create USER_STATE reference (0x4d58_0bf9).

Probe 4 (`04c534e9`, module `2026-12-22-1802`): one-shot `ctxsw_reset` in the poll fired
exactly once (status OK), METHOD_ADDR unchanged (0x0085b1c0), `CU SMOKE rc=124`. But the
post-create reference (0x4d58_0bf9) also reads 0 in the working state: the register reads 0
when idle (`ctxsw_reset` itself treats bit4==0 as "halted"), so USER_STATE=0 at the stall is
not evidence of FE disengagement and the audit-B discriminator is void — probes 2–4 are all
negative. Next: probe 5 — pagepool/attrib CB regs are never host-programmed at runtime
(probe 3 did bundle only) and the VRAM patch list carrying them may never replay (pre-probe-3
polls read bundle regs 0, not runtime VA); one-shot full stock `commit_global_buffers` with
runtime VAs in the poll, with pre/post pagepool-reg samples (notes 0x4d58_0c00..08).

Probe 5 (`d39ceea6`, module `2026-12-22-1808`): negative, but proves two things. First
poll reads (notes 0x4d58_0c00..03) show FECS load restored pagepool/attrib CB regs with
**golden-space** VAs (0x40800c = 0x00040650, 0x418810 = 0x8000406d) — the VRAM patch list
never overwrites them with runtime VAs (replay absent or image-restore wins). The one-shot
host `commit_global_buffers` returned true and the runtime values persist in later polls
(0x40800c = 0x01180300, 0x418810 = 0x80118040; size word 0x80000000 either way), yet FE still
stalls at SET_OBJECT (`CU SMOKE rc=124`). CB-register VA divergence is therefore not the
blocker (at least not once FE has wedged). Remaining never-tried stock item: priv-access
maps at promote (audit G / discriminator 3); also open is why patch replay never lands.

Probe 6 (`316b2d11`, module `2026-12-22-1815`): rewrite the slot image's saved CB base
words to runtime VAs at promote. Void as designed: the first promote dump shows golden
words (ctx+0x904 = 0x00040450 bundle, +0x90c = 0x00040650 pagepool) but the second
promote already shows runtime words (0x01180100 / 0x01180300) — firmware patch replay
does edit the VRAM image, just not before live-register restore. Promote-#1 rewrite
counts were bundle 1 / pagepool 1 / attrib 0; stall unchanged (`CU SMOKE rc=124`),
first-poll live regs still golden.

Probe 7 (module `2026-12-22-1821`): full-image scan for golden CB words at promote.
Counts at promote #1: bundle x5, pagepool x5, attrib GPC-form (0x8000406d) x30, plain
page and VA>>8 forms x0. Image fully runtime before load, yet first-poll live regs
still golden (0x40800c = 0x00040650, 0x418810 = 0x8000406d). So live restore does not
source these regs from the image words scanned — or from the slot image at all.

Probe 8 (module `2026-12-22-1828`): PDE->PTE walk for main ctx VA 0xf00200000 at
promote (notes 0x4d58_0e00..07). PDE960 decodes to big table 0xdc304000 / small table
0xdc053000, but both PTE[0] are empty (big raw lo = 1, small raw lo = 0; phys 0).
Slot phys = 0xdc073000, template phys = 0xdcbba000. Root cause found in git history:
commit `74bcea61` (2026-12-22 17:26) replaced the promote-time
`uvm_map_range(pdb, pdb, main_va, phys, size, true)` with a no-op "retain already
mapped" experiment; nothing else maps main_va, so firmware load has fetched through
an unmapped PTE since then (all probes since 17:26 ran with this defect; the stall
itself predates it).

Probe 9 (module `2026-12-22-1834`): restore the `uvm_map_range` call in promote
(probe-7 image rewrite kept). Map result note 0x4d58_0017 = 1. First-poll live CB
regs are now runtime from the start (0x40800c = 0x01180300, 0x418810 = 0x80118040) and
METHOD_ADDR latches 0x0085b1c0 (the working test-channel value; previously
0x0d00b1c0). Header words at first poll: count 0x38 at ctx+0x10, patch VA
0x118000000 at +0x14/+0x18, mode 1 at +0x1c. GP_PUT = GP_GET = 1 still frozen and
`CU SMOKE rc=124`: entry 0 is consumed and FE stalls inside entry 1 with correct
load state. Remaining stock item never A/B'd: priv-access maps (audit G). Host
restored golden after each run.

Probe 10 (`447394cb`, module `2026-12-22-1841`): dump slot + template ctx header
words 0x00..0x100 and the shared patch list at first promote. Slot and template
headers are identical except the patch-header words (+0x10 count 0x38,
+0x14/+0x18 patch VA 0x118000000, +0x1c mode 1; template zero) and +0xf4 (slot 0
rewritten by `header_values`, template 2). The priv words +0xa0/+0xa4/+0xa8 are
0 in both images and the +0x8 priv-ctl word is 4 in both, so a priv-access-map
pointer divergence in the header is ruled out (audit G via header pointer:
dead). Patch list = 56 entries, exactly `commit_global_buffers` with runtime
VAs and real geometry (entries 0..15 global CB regs; 16..55 per-PPC attrib
regs). Stall unchanged (`CU SMOKE rc=124`, METHOD_ADDR 0x0085b1c0, GP_PUT =
GP_GET = 1). Poll-time VA walks all decode valid now: GPFIFO VA 0x200000000,
pushbuffer page 0x202b00000, main_va -> slot phys 0xdc073000, bundle
0x118010000, semaphore VA. Next: probe 11 dumps GPFIFO entries 0..3 and the
entry0/entry1 pushbuffer heads. Host restored golden after the run.

Probe 11 (`2b3ada28`, module `2026-12-22-1848`) and probe 12 (`c7f60c30`, module
`2026-12-22-1853`): GPFIFO/pushbuffer dump probes, both void. Probe 11 fired on
the first poll and probe 12 at 18:53:54 despite the `main_va_poll != 0` /
GP_PUT >= 1 gate: both translated `gpfifo_va` through a non-libcuda channel's
PDB, yielding phys 0xffc00000 (past the 3584 MiB VRAM limit) and PRI-fault
entry reads (0xbad0ac46...); decoded-entry count 0. The CCSR channel visible
at early polls is not the libcuda compute channel (or its instance PDB is not
the runtime tree). Probe 13 additionally gates on `pdb_phys ==
legacy_tree_root`. Stall unchanged in both runs (`CU SMOKE rc=124`). Host
restored golden after each run.

Probe 13 (`f5ad74eb`, module `2026-12-22-1859`): the tree-root gate fired at
the stall (19:00:01: pdb = tree root 0xdc306000, gpfifo_va 0x200000000,
GP_PUT = GP_GET = 1), and translate agrees with `note_va_walk` at the same
poll: the GPFIFO PTE points at phys 0xffc00000 (raw PTE
0x00000004_00ffc003, aperture SysMemCoh) — the top 4 MiB of the 4 GiB FB,
past our 3584 MiB limit, where PRAMIN reads return PRI-fault words
(0xbad0ac46...) instead of data. So probes 11-13 are void on the read path,
not the gate. Probe 14 reads the GPFIFO and pushbuffers through BAR1
(`bar1_bringup::read_vram32`). Stall unchanged (`CU SMOKE rc=124`). Host
restored golden after the run.

Probe 14 (`257c6f1d`, module `2026-12-22-1905`): BAR1 reads fail too — every
`read_vram32` at phys 0xffc00000 returns failure (0xffffffff sentinel; the
decoded count of 4 is bogus). Finding from the walk data: the GPFIFO phys
0xffc00000 (top 4 MiB of the FB) is a client-heap allocation above the
3584 MiB `vram_limit_mb` clamp and outside the internal arena window (cursor
0xdd000000, floor 0xc4000000 at 3584 MiB capacity); host-side PRAMIN/BAR1
cannot decode phys >= 0xe0000000 (PRI faults / BAR1 map failure) while
PBDMA's fetch through the SysMemCoh PTE evidently can (entry 0 consumed).
No PFIFO or GR interrupt is pending at the stall (0x2a00 = 0, 0x400100 = 0).
Next A/B: same module with `vram_limit_mb=4096` — if the stall clears,
FB-size programming is implicated for FE-side fetches of libcuda buffers
allocated in the top 512 MiB. Host restored golden after the run.

A/B (`vram_limit_mb=4096`, same module): negative — `CU SMOKE rc=124`,
GP_PUT = GP_GET = 1, GPFIFO phys still 0xffc00000, BAR1 reads still fail
(BAR1 resource length bound in `nv_rs_pci_bar1_map`). FB-size programming
is ruled out as the stall cause. Reframing from GP_PUT = 1: libcuda has
submitted exactly one entry, so the wedge is likely *inside entry 0*
(the context-creation synchronous pushbuffer) rather than entry 1 — if
`cuCtxCreate_v2` never returns, the launch entry is never submitted.
Probe 15 therefore reads the GPFIFO through host sysmem: the GPFIFO PTE
is SysMemCoh at host phys 0xffc00000 (48 GiB host RAM), so a new
`nv_rs_sysmem_read32` ioremap shim reads entries and pushbuffer heads.
Host restored golden after the A/B run.

Probe 15 (`a26209e2`, module `2026-12-22-1918`): the ioremap read path fires
(19:18:34, GP 1/1) but every GPFIFO entry word and pushbuffer word reads
0xffffffff, and the entry-0/entry-1 VA walks in the probe come back empty
(bogus FF entries decode to unmapped VAs). Decisive external check
(`/sys/firmware/memmap`): host phys 0xffc00000 is inside the Reserved
e820 hole (0xff000000 Reserved; below-4GiB System RAM ends ~0x79e00000) —
it is neither RAM nor framebuffer. So the SysMemCoh PTE does not encode
the data page's real host phys, which means PBDMA's fetch also goes to
the hole: entry 0 "consumed" (GP_GET advanced) with garbage input is
consistent with the FE-internal wedge and no exception. New prime
suspect: `nv_rs_rmapi_os_page_dma_batch` returns `dma_map_page` results
— with VT-d enabled (vfio iommu groups exist) that is an IOVA, not
`page_to_phys`; writing the IOVA into the GPU sysmem PTE points the GPU
at the wrong host address. The in-C probe print (`batch_map: dma/phys/
w0..w3`) never fired in any run: GPFIFO pages at map time were already
`encoded[]`-preset, skipping both the print and fresh `dma_map_page`.
Probe 16 prints dma vs phys vs contents on the preset path too. Host
restored golden after the run (llama active, bindings golden, /health
ok, /dev/vfio 755); CU SMOKE rc=124 unchanged.

Probe 16 (9a1406a4, module 2026-12-22-1929): batch_preset print CONFIRMS dma!=phys:
GPFIFO page dma=0xffc00000 (IOVA, preset path) vs phys=0x623ae4000. GPU PTEs carry
the IOVA, which decodes to an e820 hole in the GPU fabric's view -> entry-0 fetch
returns 0xff, FE wedges with no exception. IOMMU group 19 type is DMA-FQ
(translated), but the IOVA lives in dm->dev's domain, not usable by the GPU.
Probe 17 fix: nv_rs_rmapi_os_page_dma_batch now returns page_to_phys() in
dmas_out (both callers feed GPU PTEs: uvm_node map_page_4k_kind and gsp_route
map4k_range_sysmem); dm->encoded keeps the IOVA for dma_unmap pairing.

### Probe 17/18 — IOVA revert + class-swap offset fix (2026-12-22)

Probe 17 (PTE carries real phys) regressed GP_GET 1->0: PBDMA fetch
translates through the device IOMMU domain, so the dma_map_page IOVA
in the PTE was correct; probe 15's FF reads were the CPU ioremap path
being rejected for RAM. Probe 17 reverted in probe 18.

CPU-side dump (debug_dump_channel, probes 16-17 runs) gives entry 0:
va 0x2_00200000, 45 dwords, priv=0; pushbuffer = SET_OBJECT 0xb1c0,
then methods 0x20012040/0, 0x20012085/0x01000000, 0x200120c4/0x502,
0x200426c0 sema 0x2_02a0fff0, then countdown repeats. The long-standing
debug_patch_pb0 countdown rewrite fired in probes 16-17 (note 0b70)
without unblocking. Its class-swap (0xb1c0->0xb197) never fired: it
read/wrote byte 8 instead of byte 4.

Probe 18: revert probe 17; fix swap offsets (byte 4, preserve high
word); disable countdown rewrite to isolate the class-swap variable.

### Probe 18 (2e765a7a, module 2026-12-22-1940) — class swap fired, stall unchanged
- Probe17 reverted (dmas_out back to encoded IOVA). debug_patch_pb0 class swap fixed to byte 4
  (SET_OBJECT data is high half of u64#0): notes 0b73=0xc1a9 fired at 19:41:26, data word now
  0xb197. Countdown rewrite disabled. CU SMOKE rc=124 unchanged; GP_PUT=GP_GET=1 frozen;
  semaphore page all-zero (release never landed). Conclusion: compute-class SET_OBJECT is NOT
  the blocker — FE wedges at/before the first method regardless of class. Next: probe 19 walks
  entry0's own pushbuffer VA 0x200200000 (never verified mapped; probe10 walked 0x202b00000)
  and dumps FE bundle state vs test channel.

### Probe 19 (c6786df8, module 2026-12-22-1946) — pushbuffer/sema VAs ARE mapped; stall FE-internal
- Poll walks at the stall (notes 0x4d58_02e4+ pushbuffer VA 0x2_00200000, 0x02f4+ sema page
  0x2_02a0f000) are stable and valid: PDE present, small PTE valid=1, aperture=2 (SysMemCoh),
  kind=0, privilege=1; pushbuffer PTE raw 0x00000004_00fc0003 -> IOVA 0xfc000000; sema PTE raw
  0x00000004_00fbf0f3 -> IOVA 0xfbf0f000. So entry0's page and the semaphore page were never
  missing from the tree PDB — the unmapped-pushbuffer hypothesis is dead. CU SMOKE rc=124
  unchanged, GP_PUT=GP_GET=1 frozen. Host restored golden (llama active, bindings golden,
  /health ok, /dev/vfio 755). Next: FE/GR resident-state dump at the stall vs the working
  test channel (bundle address/state regs), and remove the probe-18 class swap (proven not
  the blocker; keep the pushbuffer stock).

### Probe 20 (c5e3baa6, module 2026-12-22-1954) — promote-time alias replay; no cure
- Replayed the aliased compute method-init list (1333 entries, note bd5) inside
  promote_ctx, before libcuda can ring the doorbell; also removed the probe-18
  class swap (PB0 stock again) and disabled the late poll replay. CU SMOKE rc=124
  unchanged, PUT=1/GET=1 frozen, sema zero. Interpretation: replay lands before
  GPCCS ctx load-in, which plausibly overwrites FE method-shadow state; or the
  wedge is not shadow-content at all.

### Probes 21/22 (f2581c89 / 7e1c0e21, modules 2026-12-23-0342 / -0432) — libcuda never kicks
- Added debug_truncate_pb0 (zero PB0 countdown words 8..167) called at promote +
  poll retry. Truncate fired only at first poll (PB0 not written at promote).
  **GP_PUT=GP_GET=0 at every poll — libcuda never submitted.** Kernel-side state
  (8 promotes with replay, runlist submits, bindings, USERD) identical to kicking
  runs; no RM_CONTROL failures. CU SMOKE rc=124 both runs.
- Probe21 also dumped the CWD cluster: most 0x405b04-3c read PRI-error
  0xbadf5040 on GM204; 0x405b10=0x1000; 0x405b20=0x4000000. Removing that dump
  (probe22) did not restore the kick, so the dump was not the cause.
- Probe23 (below) removed the promote-time truncate call; PUT=1 returned in the
  very next run, so the promote truncate call is the prime suspect for no-kick
  (mechanism unproven: it returned false without writing at promote, so possibly
  the SITE0 lookup side effects, or an environment difference).

### Probe 22b/c (ce8b44d0 / 798b870f) — variant A hangs; 0x405b10 write inert
- Variant A (64 fresh + 6 same-VALUE repeats) in the GRAPHICS test channel hangs
  (0x65/step3). Writing stock-GV100 0xff001800 to 0x405b10 pre-submit: readback
  0x1000 (only bit12 implements on GM204), still hangs. Both runs were
  graphics-class; see probe23b for why that confounds the conclusion.

### Probe 23 (e24e08af, module 2026-12-23-1226) — variant selector + wedge sweeps
- New module params test_pb_variant (0=stock71 countdown, 1=64 fresh VALUE832,
  2=64 fresh + 6 same-VALUE repeats) and test_compute_first. Wedge sweep
  (FE/FECS regs + live CWD tables 0x405b60-0x405bb4 + object table +
  ctx-image shadow) dumped at end of every test run, plus a one-shot sweep in
  the libcuda poll (notes 0x4d58_0e40+).
- Libcuda stall sweep: live CWD tables POPULATED post-load (0x405b60=0x21100130,
  SM_ID populated) — load does not zero them. Object table slots 0-3 =
  {0xb197,0xb1c0,0xa140,0x902d} (compute present). Template==slot shadow
  (0x244=0xaf, 0x248=0xfc0, 0x24c=0xbf, 0x250=0x104c). ESRs 0x404490/0x404600 =
  0x80000000. **Load-corruption of CWD tables: dead.** PUT=1 restored (see above).
- Graphics-first variant=1 (clean reload verified): hangs, sweep identical to
  variant=2. Trap regs 0x400704=0x248 / 0x400708=0x3403f in both = first write
  data in both variants (ambiguous), OR first-repeat data in variant 2.

### Probe 23b (c0b17b85, modules 2026-12-23-1236 / -1236c) — compute-first: variants 1 AND 2 pass
- test_compute_first=1, variant=1: compute status 0/step5, gr_sem+host_sem landed
  (PASS, replicating Dec 22). Graphics (second): 0x65/step3.
- test_compute_first=1, variant=2: compute status 0/step5, both semaphores
  (PASS). Graphics: 0x65/step3.
- Conclusions: (1) Same-VALUE VEID repeats do NOT wedge the compute class — the
  Dec 22 stock-countdown wedge trigger is the VALUE change 832->831 on the
  repeat (test-resident ctx). (2) Graphics-class 0x248 wedges regardless of
  variant/order — likely an invalid/trapping method for class 0xb197 (0x248 is
  SET_CWD_REF_COUNTER in clb1c0.h, the compute class header); graphics test
  results do not transfer to the libcuda compute channel. (3) Libcuda channel
  still wedges before the word-8 semaphore release in all runs (rc=124), i.e.
  earlier than the test channel's write-65 point — load/restore state remains
  the open differentiator for the libcuda path. Host restored golden after each
  run (llama active, bindings golden, /health ok, /dev/vfio 755).

### Probe23c/24 — variant=0 trap point; FE force-on inconclusive (2026-12-23)
- Variant=2 compute-first (same module): compute PASSES end-to-end (step 5,
  both semaphores) — same-VALUE VEID repeats drain. Libcuda sweep: live CWD
  tables populated post-load (load does not zero them), object table slots
  {0xb197,0xb1c0,0xa140,0x902d} (4 slots, PRI beyond), shadow template==slot.
- Variant=0 compute-first: HANGS. Trap regs pinpoint the wedge: trapped addr
  0x10248, trapped data 0x33fff = write #65, the first VALUE-changing
  ref-counter update (VEID 63, VALUE 832->831). So the compute wedge trigger
  is precisely a VALUE-changing update to a VEID whose previous update is
  unconsumed; same-value rewrites drain. Graphics-class 0x248 wedges are
  separate (likely class-invalid method; graphics variant1 hangs identically
  to variant2, trap data = first write).
- Probe24: FE power-mode force-on in the test channel (0x404170=0x12 left
  set) — readback 0 (MODE bits do not read back; engagement unconfirmed),
  variant=0 still hangs with identical trap. FECS/GPCCS/BE force-clocks were
  already active in all Dec 23 test runs. Consumer still unidentified;
  candidates: per-GPC GPCCS processing, FECS ctxsw mailbox path (mbx0/mbx2=1
  at stall), DS constraint regs (0x405830 is genuine GM20x REA, differs from
  GV100 trace legitimately).

### Probe25 variant=3 (70883c62, 2026-12-23) — VALUE-change hazard per se
Variant3 (VEID63 VALUE832, then VALUE831 at write #2, then fresh VEIDs)
hangs compute-first with trap data 0x33fff = write #2. The wedge needs no
slot fill: a VALUE-changing ref-counter update to an unconsumed VEID stalls
the FE permanently in our bring-up (same-value rewrites drain, variant2).
Probe26 tests GR_CLK_GATE_CTRL (0x400088=0xe007bfe7 pre-submit) as the drain
enable.

### Probe26 (c04f9464, 2026-12-23) — GR_CLK_GATE_CTRL negative
Writing region-6 value 0xe007bfe7 to 0x400088 pre-submit (readback exact)
does not unblock variant=0: identical trap (0x10248/0x33fff). Clock-gate
bits are not the CWD drain enable.

Probe 27 (`ba8b7e34`, module `2026-12-23-1315`): temporal split — entry0 ends
after CWD write #1, 1 s delay, entry1 starts with the VALUE-changing write #2.
Still wedges (trap 0x33fff). The drain never happens (state), it is not merely
slow. Probe 28: explicit fecs_bind of the test instance pre-doorbell plus
PMC GR enable and 0x400080 = 0x30003e2, variant=0 compute-first.

### Probe28 (d09200dd, module 2026-12-23-1320) — fecs_bind+enables negative
- Pre-submit: explicit fecs_bind(test inst) + PMC_ENABLE|GR + 0x400080=0x30003e2.
  Compute variant0 still hangs (0x65/step3); trap signature changed
  (addr 0x80070000, data 0) — FE state perturbed, not cured. Region-8 save
  list does not shadow 0x400088/0x404170/0x400080/PMC.
- Region-7 parse: NO 0xb197 entry for method 0x248 (index 0x92 maps only to
  2D 0x902d). Unified theory: FE MME shadow store is per-ctx and our loaded
  copies start empty; test compute passes only via pre-doorbell alias replay,
  graphics gets none, libcuda promote replay is pre-load (clobbered) and poll
  replay post-wedge. Probe29: native region-7 replay for graphics too.

### Probe29 (de89e6fc, module 2026-12-23-1328) — native replay does not cure graphics
- Native region-7 list stashed at creation and replayed pre-doorbell for the
  graphics run (stash/plumbing verified by inspection). Graphics variant=1
  still hangs, trap identical (0x248/0x3403f at first write). Conclusion:
  method 0x248 has no graphics bundle (region-7 index 0x92 = 2D only) and FE
  traps on it for 0xb197; graphics test channel is not a valid CWD instrument.
  Compute test channel (valid) stands: fresh<=64 pass, VALUE-change repeats
  wedge forever, same-value repeats drain.
- Probe30: add trap regs (0x400704/708/40060c) + FE_METHOD_ADDR to the shared
  sweep so the libcuda channel's own wedge method is named at its first poll.

### Probe30 (8d29e7b5, module 2026-12-23-1333) — libcuda FE trap datum
- Variant=1 compute-first: test compute PASSES (Dec22 replicated). Libcuda PUT=1
  spins rc=124; poll sweep fires first poll: trapped addr (0x400704) =
  0x80070000, trapped data = 0, GR pending (0x40060c) = 0, FE_METHOD_ADDR =
  0x0085b1c0 (probe20 promote alias replay latch).
- nvgpu trap fields: method = bits[13:2], subch = bits[18:16]. Clean test
  wedge 0x10248 = subch1/method0x248 exact. Libcuda 0x80070000 decodes
  method 0 (SET_OBJECT) with bit31 set and subch field 7 (invalid) — libcuda
  FE traps at class bind/bundle fetch in the loaded ctx, a different point
  than the test VALUE-change wedge. Matches probe28's perturbed signature.

### Probe31 (8c023277, module 2026-12-23-1340) — variant8 passes without replay
- Compute variant8 (variant1 PB, alias replay SKIPPED) PASSES end-to-end.
  Store-per-ctx theory dead for compute: alias replay is not what makes the
  test channel pass. Libcuda trap unchanged (0x80070000 = method0/bit31/subch7,
  data 0). Pass-run trap latch 0x80010248 = method 0x248 subch1 (benign).
- Libcuda instance words at stall all sane (PDB, limit, sig, subdev
  0x30000001, GP_BASE 0x2_00000000/1024 entries, PUT=GET=1, bundle regs
  runtime). RAMFC builder diff (test ramfc_words vs fifo initialize_ramfc):
  test-only 0x9c=0x100; libcuda-only 0xf4=0x1000, 0xac bit17 (stock-faithful);
  acquire identical (0x7ffff902). Probe32: dump RAMFC key words at promote,
  set 0x9c=0x100.

### Probe32 (67662911, module 2026-12-23-1346) — 0x9c already present; privilege found
- RAMFC pre-dump at promote (notes 0x4d58_0c90-95): e4=0x20 (libcuda channel
  PRIVILEGED), 0x9c=0x100 already (fifo path writes it; static diff missed),
  0xf4/0xac/0xfc/0x218 = 0. Probe32 write was a no-op; stall unchanged.
- New differentiator: privilege (test e4=0 vs libcuda e4=0x20). Probe33:
  variant9 = variant1 PB + privileged RAMFC in test channel.

### Probe33 (e22df18f, module 2026-12-23-1352) — privileged test channel passes
- Variant9 (test compute, RAMFC e4=0x20 privileged, variant1 PB): PASSES.
  Privilege alone does not reproduce the libcuda trap; priv-access maps not
  required for FE dispatch (test channel has none). Test channel also applies
  a real patch list (REPORT_PATCH=544), so patch application is not the
  differentiator either. Bundle CB span (128KiB) covers content (<=0x1e100).
- Remaining test-vs-libcuda diffs: address-space layout (test low VAs vs
  tree high VAs), instance builder path, schedule path. New suspect:
  instance VA-limit hi word (inst+0x20c) never dumped; lo=0xffffffff seen.
  Probe34 dumps limit/WFI/method-buffer words at promote and widens the
  limit hi if short.

### Probe34 (d87fab99, module 2026-12-23-1400) — VA-limit innocent
- Inst dump at promote: limit hi (inst+0x20c) = 0xff (full 40-bit, no fix
  needed); WFI ptr correct (main_va|4); method-buffer/subctx words 0;
  PB_HEADER/timeslice match test constants. Trap unchanged 0x80070000.
- Remaining libcuda-only interventions never A/B'd since probe9: probe6/7
  slot-image rewrite and probe20 promote alias replay. Probe35 disables
  both in the libcuda promote path.

### Probe35 (02b1ec2e, module 2026-12-23-1406) — retained stack innocent
- Probe7 image rewrite + probe20 promote replay disabled in libcuda path:
  trap signature identical (0x80070000/0), PUT=GET=1, sema zero, rc124.
  Live bundle regs go runtime by 2nd poll even without rewrite (patch
  replay at load works; probe5's "absent" was first-poll timing).
- Remaining diffs: schedule path (driver legacy runlist entries count=1
  vs stock/test TSG count=2), VA layout, instance builder. Probe36:
  post-submit/pre-doorbell fecs_bind in test channel on variant0.

### Probe36 (19acd393, module 2026-12-23-1412) — fecs_bind post-submit negative
- Explicit FECS bind of the test instance after submit (pre-doorbell):
  variant0 still hangs, trap identical (0x10248/0x33fff). Libcuda sweep trap
  changed to 0x10248/0x33ffe (write #66) — libcuda wedges at the same CWD
  VALUE-change write as the test channel (audit-A equivalence supported);
  earlier 0x80070000 signature was stale latch/sweep timing.
- Probe37: GR interrupt enables (stock: 0x40013c=0x3901f3, 0x400140=0x100,
  0x400148=0x110) written pre-submit in the test channel — our bring-up
  never writes 0x4001xx; trap recovery may be interrupt-driven firmware.

### Probe37 (f88efe77, module 2026-12-23-1418) — GR intr enables negative
- Stock enable block (0x40013c=0x3901f3, 0x400140=0x100, 0x400148=0x110)
  written pre-submit: GM204 readbacks mostly masked (40013c -> 0x10001,
  400140 -> 4, 400148 -> 0x100). Variant0 still hangs, trap identical.
- REA graphics.md:426: stock GR handler _nv032696rm reads 0x400100 +
  trap regs 0x400704/708/70c, toggles GR FIFO access (_nv033529rm),
  clears by write-back — "or the engine stalls on the first error".
  Probe38 performs that sequence at the wedge in the test channel.

### Probe38 (5583563e, module 2026-12-23-1429) — trap service negative (timing/bits)
- One-shot service at gr_sem timeout: intr=0, trap regs read 0 (FE had not
  latched yet), FIFO bit16-only toggle, re-poll failed. Libcuda unchanged.
- _nv033529rm disasm: toggles BOTH 0x400500 bits 0+16 (mask 0x10001).
  _nv032696rm: single read of intr/trap regs, per-bit W1C loop, no FECS
  mailbox writes. Probe39 waits for the trap latch (poll 0x400704) and
  repeats the exact stock sequence up to 8x.

### Probe39 (e4751334, module 2026-12-23-1436) — BREAKTHROUGH: trap service cures variant0
- Wait-for-trap stock service loop in the test channel: compute variant0
  PASSES end-to-end (status 0, step 5, both semaphores) — first pass of the
  stock 71-write PB0-shaped pushbuffer. FE traps on VALUE-changing
  SET_CWD_REF_COUNTER writes and stays trapped until serviced; the stock
  handler shape (toggle GR_FIFO_ACCESS bits 0+16 via _nv033529rm, read trap
  regs, write-back-clear intr) is the drain/recovery mechanism. GR intr
  reads 0 throughout; service works via trap-reg polling.
- Probe40: same service loop in the poll path (service_interrupts) for the
  libcuda channel — expect cuCtxCreate to complete.

### Probe40 (2854e1cf, module 2026-12-23-1444) — poll trap service gate too narrow
- Poll service gated method==0x248 never fired for libcuda: first trap is at
  SET_OBJECT (0x80070000/data0). Probe41 widens gate to any new trap
  ((addr,data) changed), notes moved to 0x4d58_0c10-12.

### Probe41 (cc126e6a, module 2026-12-23-1450) — change-gate blocks re-service
- Poll service on any NEW trap: fired once (SET_OBJECT trap), then the
  (addr,data)-change gate blocked repeats and the FE never resumed.
  Probe42 removes the change-gate: service every poll while trapped.

### Probe42 (ee7bd5c0, module 2026-12-23-1455) — unconditional service, still wedged
- Poll service fired repeatedly at trap 0x80070000/data0 (SET_OBJECT):
  FIFO-toggle service cannot resume this trap class (unlike test CWD traps).
  Driver runlist submit already includes TSG header (count=2 verified in
  journal) — schedule-format theory dead. PDE960/1120 big halves are
  valid-but-preserved; small PTEs carry the mappings and GPCCS load worked.
- Probe43: skip test channels entirely (test_skip=1) — smoke-only run to
  test whether test-channel load/preempt interferes with the libcuda ctx.

### Probe43 (db22f13e, module 2026-12-23-1502) — test-skip confounded
- test_skip=1: golden OK, promote OK, but cuCtxCreate returns 999 UNKNOWN
  immediately (no spin, no poll sweep). Activation depends on test-channel
  side effects; interference theory untested by this route. Parked.
- Region7 data field is not a bundle offset (max 0xffffffff).
- Probe44: 5s delay between submit (ctx load) and doorbell in test channel
  (idle-preempt/save-corruption discriminator).

### Probe44 (29f4d258, module 2026-12-23-1506) — idle-after-load innocent
- Variant10 (5s delay between submit/load and doorbell): compute PASSES.
  Idle preempt/save corruption ruled out. Remaining diffs: VA layout
  (test PDE1 small-only vs libcuda PDE960/1120 big-half valid), instance
  builder, sysmem vs VRAM buffers.
- Probe45: dump PDE960 big PTE[0] before/after promote mapping and
  populate big PTEs in uvm_map_range (big-half preference suspect).

### Probe45 (f56f61af, module 2026-12-23-1512) — big PTE dump wrong index
- PDE960 big PTE[0] reads 1/0 before and after (index 0, not main_va's index
  32), and the populate loop skipped the first chunk (round-up bug), so the
  theory was neither confirmed nor refuted. Smoke rc=124 unchanged.
- Probe46: chunk loop includes first chunk; dumps read big PTE[32].

### Probe45/46 (f56f61af/96592207, modules 1512/1517) — big-PTE theory dead
- PDE960 big PTE[32] was 0/0 before mapping; populated correctly by
  uvm_map_range (0x00dc0711 -> slot phys). Smoke unchanged rc=124, trap
  still 0x80070000 at SET_OBJECT. Big-half preference ruled out.
- Probe47: variant11 puts the test Space at VA base 0xf0000000 (PDE960,
  libcuda-like layout) to test VA-layout dependence.

### Probe47 (cb82e017, modules 1525) — VA layout confirmed as differentiator
- Variant11 (test Space va_base=0xf0000000, PDE60): compute traps at
  SET_OBJECT with the exact libcuda signature (0x80070000/data0), step2.
  Low-VA test Space (PDE1) passes the same PB. Bisect PDE threshold next
  (variants 12/13/14 = PDE2/16/32).

### Correction: probe47 variant11/12 failures were a Space bug, not VA layout
- `Space::writes()` computed PTE indices from `va_start()` ignoring
  `layout.va_base`, spilling PTEs past the table end for va_base variants.
  Variant11 (PDE60) and variant12 (PDE2) failures are therefore invalid as
  VA-threshold evidence. Fixed (va_base-aware start, mirror directory_entry).
  Rerun variant11 for a true read.

### Probe47-fix (fec46418, module 2026-12-23-1531) — PDE60 passes with fixed Space
- Variant11 (va_base 0xf0000000) PASSES after the writes() va_base fix.
  VA-layout theory dead. Remaining >4GiB sub-theory (bundle VA bit32+):
  variant15 (va_base 0x100000000, PDE256) tests it.

### Probe47b (11e95d8a, module 2026-12-23-1537) — variant15 PDE256 passes
- Va_base 0x100000000 (bundle VA >4GiB): compute PASSES. VA layout fully
  innocent (PDE1/60/256 all pass). Libcuda trap unchanged.
- Probe48: full libcuda instance-word dump at promote vs test constants;
  pagepool/attrib PDE walks in poll sweep.

### Probe48 (48070ba0, module 2026-12-23-1542) — instance words match test
- Full libcuda instance dump per promote matches test constants (PDB,
  limit lo/hi, sig, acquire, PB_HEADER, subdev, 0x9c, privileged e4,
  WFI). Pagepool/attrib walks valid. Instance-builder theory dead.
- Probe49: variant17 = preempt+resubmit cycle in test channel before
  doorbell (save/restore corruption discriminator).

### Probe49 (edbf4b04, module 2026-12-23-1549) — preempt cycle passes (caveat)
- Variant17 (PREEMPT TSG + 1s + resubmit before doorbell): compute PASSES.
  Resubmit flag read 0 (cycle may not have engaged — preempt poll result not
  reported), so idle-preempt theory is neither confirmed nor cleanly refuted.
- Libcuda unchanged (trap 0x80070000). Probe50: slot-vs-template full-image
  word compare at promote (CE copy integrity).

### Probe50 (5116911c, module 2026-12-23-1555) — slot image == template
- Full-image compare at promote: 0 mismatches (header words excluded).
  CE slot copy clean; image innocent. Probe51: verified preempt+resubmit
  cycle in test channel (probe49 cycle engagement was unconfirmed).

### Probe51 (838bc403, module 2026-12-23-1601) — preempt pre-PUT is vacuous
- Variant18 passes, but the preempt/resubmit cycle ran before any PB
  execution (nothing saved) and resubmit status extraction was
  misaligned. Probe52 (variant19): execute entry0 fully, then verified
  preempt+resubmit, then entry1 minimal PB.

### Probe51 (838bc403, module 2026-12-23-1601) — vacuous preempt
- Variant18 passes, but its preempt+resubmit ran before any PB execution
  (nothing saved) and status extraction was misaligned. Probe52
  (variant19): execute entry0 fully first, then verified
  preempt+resubmit, then a minimal entry1.

### Probe52 (e65e7960, module 2026-12-23-1607) — verified preempt innocent
- Variant19: entry0 executes, verified preempt+resubmit (both return 1),
  entry1 SET_OBJECT executes and completes. Self-preempt save/restore does
  not corrupt FE state. Probe53: full instance-block dump diff.

### Probe53 (4e65d60d, module 2026-12-23-1613) — PB_HEADER bit30 correlates sysmem
- Full instance dumps: libcuda vs test differ only in phys-derived words
  plus RAMFC+0x84 PB_HEADER bit30 (libcuda 0x60400000, test 0x20400000).
  No writer in our code: GPCCS sets it at load for sysmem-backed GPFIFO.
  Variant9 (privileged test) inst+0x84 = 0x20400000 (bit30 clear, passes):
  privilege innocent; bit30 tracks sysmem GP_BASE only.
- Probe54: clear bit30 in poll trap-service path; watch libcuda SET_OBJECT.

### Probe54 (a8dc024b, module 2026-12-23-1623) — PB_HEADER bit30 innocent
- GPCCS sets RAMFC PB_HEADER bit30 at load for sysmem-backed GPFIFO
  (0x60400000 read at first service). Clearing it in the poll trap
  service does not resume the FE: trap stays 0x80070000 (SET_OBJECT).
  Stock sets bit30 too (sysmem PB is stock), so it is a bystander.
- GPCCS-written fetch-state words (inst+0x50..0x60, +0x74, nonzero only
  in libcuda instance) are the next unsampled suspect area.

### Suspect #1/#3 audit (Dec 23) — fetch-state words + PTE flags innocent
- Libcuda-only inst words +0x50..0x60 decode as active PBDMA fetch
  descriptors (+0x54 = GP_BASE>>12, +0x5c low = PB0 length 0xb4);
  test zeros are post-teardown timing. +0x74=0xbab0cf0d unknown stamp.
- Sysmem PTE flags audit clean vs pr1623 (kind 0=pitch, VOL=0 cached,
  SysMemCoh, privilege set). Remaining: inter-channel preempt (untested
  cleanly), handler bit-cases for SET_OBJECT trap class.

### Handler disasm (_nv032696rm) — trap case needs no callback for our traps
- Bit 0x10 (trap) case: FIFO off at entry, read trap regs + object-table
  class (subch remapped by _nv033032rm when bit31 set), FIFO bit16 on,
  _nv031677rm dispatch, mask bit set, W1C 0x400100=0x10, resume.
- _nv031677rm dispatches per-(class,method) callbacks from a .rodata
  table; 0xb1c0 registers only 0x1528/0x220/0x228. Method 0x248 and
  method 0 (SET_OBJECT) have NO callback (status 0x30, plain resume).
  Our poll service is equivalent to stock for these traps; libcuda's
  re-trap loop therefore means bundle fetch itself fails in its ctx.

### Probe55 (f465ce9b, module 2026-12-23-1638) — GPCCS load stamps differ
- Fair-timing mid-run inst dump: GPCCS writes +0x50..0x74 at load in both
  channels with structurally different contents (test: ctx size/magic
  0x600dc0de at +0x74; libcuda: GP_BASE fetch descriptors, stamp
  0xbab0cf0d). USERD aperture/VA identical. Probe56: FE MME store
  readback for (0xb1c0/0xb197, method 0x248) in test + libcuda channels.

### Probe56 (214d18e0, module 2026-12-23-1647) — store readback protocol invalid
- All FE MME store readbacks (index write without trigger) = 0 in both
  passing test and trapped libcuda channels: inconclusive, not innocent.
- Probe57: dump live CWD_FS (0x405b00) in both channels (never swept;
  image shadow reads 0xaf vs floorsweep 0xd04).

### Probe57 (91dbebc7, module 2026-12-23-1655) — CWD_FS innocent
- Libcuda live CWD_FS = 0xd04 (correct floorsweep value, not shadow
  0xaf). Test sweep reads 0 post-teardown (timing). Probe58: defer PB
  write until after GPCCS load in test channel (stamp-ordering test).

### Probe58 (e0807653, module 2026-12-23-1703) — deferred PB write innocent
- Variant22 (PB written after submit+load): compute PASSES. GPCCS
  stamp-ordering theory dead. Remaining: sysmem backing (probe59
  variant23), inter-channel preempt.

### Probe59 (a977724c, module 2026-12-23-1722) — sysmem backing innocent
- Variant23 (work buffer in host sysmem, IOVA PTEs like libcuda): compute
  PASSES; mid-run GPCCS stamps are test-pattern (magic/ctx-size), so the
  libcuda stamp divergence is not sysmem-keyed either. All 8 promotes
  precede first PUT (same slot) — no inter-channel load in between.
- Probe60: full mid-run instance dump (test, pre-doorbell) vs libcuda
  poll dump — fair-timing full-word diff.

### Probe60 (03d10d29, module 2026-12-23-1732) — aligned inst diff: no smoking gun
- Anchor-corrected aligned diff (test base note 0x434801c7): all diffs
  phys-derived/timing except inst+0xec (libcuda=1 vs test=0) and WFI lo
  (libcuda GPCCS-rewrote 0x200004 -> 0xd at load; test intact 0x04000004).
- Theory: GPCCS load fetches via image CB descriptors (golden VAs,
  unmapped in libcuda PDB) before patch application => load error (0xd),
  FE state unrestored => SET_OBJECT trap. Test Space layout coincidence
  (bundle VA == creation VA) masks it. Slot-image descriptor rewrite
  (probe6/7) was only tested while main_va was unmapped (confounded) and
  disabled since probe35. Probe61: re-enable rewrite on clean HEAD.

### Probe61 (db2478c6, module 2026-12-23-1741) — descriptor rewrite negative
- Re-enabled probe7 slot-image CB-descriptor rewrite at promote (was
  disabled since probe35; only tested while main_va unmapped pre-probe9).
  Counts 5/5/30 at first promote. GPCCS load cleaner (WFI lo intact
  0x200004 vs probe60's rewritten 0xd) yet FE still traps at SET_OBJECT
  (0x80070000), CU SMOKE rc=124.

### Probe61 (db2478c6, module 2026-12-23-1741) — descriptor rewrite negative
- Slot-image CB-descriptor rewrite re-enabled: fired 5/5/30 at first
  promote; WFI lo intact at stall (0x200004 vs probe60's 0xd) but FE
  still traps at SET_OBJECT (0x80070000), rc124.
- Backwards check (on1493 reference, cuCtxCreate worked there Dec 15):
  promote is header-write + WFI + unconditional RAMFC bit16 only; retain
  has NO sema resource. Probe62 aligns ours: unconditional bit16,
  sema resource removed.

### Probe62 (2ce2d17e, module 2026-12-23-1855) — on1493 alignment negative
- RAMFC+0xac bit16 always set (was gated !mmu_v1) + sema resource removed:
  libcuda trap unchanged 0x80070000. Probe63 strips promote extras
  (CB reprogram + image rewrite disabled; main_va map kept).

### Probe63 (03415b95, module 2026-12-23-1922) — promote extras innocent
- CB reprogram (probe3) + image rewrite (probe61) disabled in promote:
  trap unchanged 0x80070000/data0, PUT=GET=1, rc=124. WFI lo intact
  0x200004. First launch produced no run (log missing); rerun negative.
### Probe64 — subcontext_words unconditional (on1493 alignment)
- channel.rs build_channel: removed `&& !maxwell` gate (fc96aeee skip);
  on1493 writes subcontext table words on Maxwell too.

### Probe64 (59f0ebb4, module 2026-12-23-1938) — subcontext innocent
- subcontext_words unconditional on Maxwell (on1493 alignment): trap
  unchanged 0x80070000/data0, PUT=GET=1, WFI lo intact, rc=124.
- Remaining on1493 divergences: runlist build, golden creation order,
  channel_alloc instance words beyond build_channel, service_interrupts
  trap handling details. Backwards diff continues statically.

### Probe65 — creation alias replay disabled (on1493 alignment)
- golden_create_gm200: ours-only 1333-entry aliased compute method-init
  replay at creation gated off (absent in pr1623-on1493). Hypothesis: it
  poisons the saved image store section.

### Probe65 (8fa7f081, module 2026-12-23-1947) — creation alias innocent
- Creation-time aliased compute replay disabled: trap unchanged
  0x80070000/data0, PUT=GET=1, WFI lo intact, rc=124. Test passes.
- Next backwards diff: va_space register_channel resources[]/created[]
  for ctx resource (probe8: main_va PTEs empty at promote despite
  map_and_bind_channel mapping resources before bind).

### Probe66 — GM200 netlist descriptor for GM204 (on1493 alignment)
- on1493 uses NETLIST_DESCRIPTOR (0x11482b8, GM200 record) unconditionally,
  incl. GM204 (its Dec 15 GM204 cuCtxCreate worked). Ours selected the
  GM204 record 0x1147fd0. A/B: Gm204 => NETLIST_DESCRIPTOR.

### Probe66 (8e0e0374, module 2026-12-23-1953) — netlist descriptor innocent
- GM204 creation with GM200 record (0x11482b8, on1493-style): trap
  unchanged 0x80070000/data0, PUT=1, WFI intact, rc=124. Revert to
  GM204 descriptor candidates.
- Remaining backwards-diff areas: adapter_start activation (Gen2 gates,
  PRAMIN canary, FB sizing), service_interrupts trap handling,
  channel_alloc tail, uvm tree creation.

### Probe67 — probe66 reverted; on1493 never validated GM200-record on GM204
- on1493-wt (Dec 15) has no RESULTS and no GM204 cuCtxCreate success
  record; f17f83ca died at RM_MAP_MEMORY validate_bar1_map rejection
  (never reached FE dispatch). Its GM200-descriptor use is inherited
  from the GM200 path, not a validated GM204 choice. Keep GM204 record
  (4f9b552f flip stands).
