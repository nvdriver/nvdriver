# PMU LS bootstrap/RTOS INIT contract (GM204, 580.178.04)

Status: static REA, no hardware probes. Sources: `gm204_acr_app_fuc5.asm` (stock ACR app,
addresses are image file offsets, runtime = file+0x100), `gm204_pmu_fuc5.asm` (PMU RTOS image,
file offsets; RTOS code IMEM = file-0x200), `gm204_pmu_desc.bin` (PMU loader descriptor),
envytools `docs/hw/falcon/xfer.rst`. Evidence labels: [A] disassembly read, [D] runtime dump
(06:45/07:30 runs), [I] inference.

## 1. What the ACR does for the PMU (falcon 0, non-lazy, bootstrap owner 0)

Per-falcon flow (`gm204_acr_app_fuc5.asm`): WPR walk (file 0x6d8..0x8ca) validates each client
(signature hash → status 4; failures 2/3/5/7) and collects non-lazy falcons (WPR header +0xc == 0)
whose `bootstrap_owner` (+8) equals the ACR's own falcon into a bitmask. The bootstrap
(file 0x4dc..0x660, runtime 0x5dc) then, per set bit:

1. **Falcon context init** (file 0x10de): id 0 (PMU) → ctx+8 = 0x10a000 (falcon register base),
   ctx+0xc = 0x10ae00 (transfer index), ctx+0x10/+0x14 = 0x174, ctx+0x20 = falcon id, ctx+0x2c =
   0x47, bytes +0x30..+0x33 = 1. Any other id → ctx+8 = 0x87000, ctx+0xc = 0x87600, +4 = 0x4000,
   +0x20 = 6. [A]
2. **Register prepare** (file 0x1433) through the register table (file 0x1264: idx→reg pairs
   0x298, 0x240, 0x100 CPUCTL, 0x10c DMACTL, 0x110, 0x118, 0x114, 0x11c, 0x280, 0x284, 0x288,
   0x28c, 0x290, 0x294, 0x108 HWCFG, 0x104 BOOTVEC, 0x260, ...; writes go to
   `D[0x10000000 | (ctx+8 + reg)]`, i.e. the falcon's own registers; every write is preceded by a
   "kick" of FECS DMEM 0xa20/0xa2c through the privileged aperture: `D[0x10409a2c] |= 0x1000000`,
   `D[0x10409a20] = (old & ~0x20) | 0x2` [| 0x80000000 when the secure flag is set]). [A]
   Confirmed writes for the PMU (host BAR0 equivalents):
   - 0x10a298 = 0x47; 0x10a280/84/88/8c = 0x47; 0x10a290/94 = 0x77
   - 0x10a240 (PMU SCTL) = 0x4000, then 0x7021, then wait until SCTL bit 14 (0x4000) reads set
   - 0x10a100 (CPUCTL) = 0, later 0x40
   - 0x10a118 = 0x1ff; a direct `iowrs I[0x174]` of `((r10-1) | (r10-1)<<16)` (r10 from the
     0x14b7 readback helper)
   - eight xfer-config RMWs via 0x12ec (PMU self path: ctx+0x31 = 1, so kind-2 direct IO):
     fields 0..7 of **PMU IO 0x10ae6c** (FBIF block, 4 bits each) set to 1 → 0x11111111
   - tail per-falcon (runtime 0x5dc): BOOTVEC (0x104) = LSB imem_offset (0x5e00);
     0x1261 sets bit 2 of transfer-index reg0 (0x10ae00 |= 4); DMEM byte 0x300 = 1 for the PMU
     (LSB field 11 bit 2 set, falcon id 0); DMACTL 0x10c = 1 only on the non-PMU path
     (field 11 bit 2 clear) — the PMU path skips it. [A, CFG-decoded]
3. **Two xfers** (file 0x4dc xfer helper 0x1c2, FUC5 xfer semantics per envytools: ext_base =
   `$xcbase`/`$xdbase` shifted left by 8; code load copies 0x100-byte pages and maps each page at
   virtual address = ext_offset):
   - code: ext_base = (region_base + image_offset − imem_offset) >> 8, ext_offset starts at
     imem_offset (0x5e00), 0x200 bytes (LSB+0xcc) → IMEM 0x5e00 (the boot stub). [A]
   - data: ext_base = region_base >> 8, ext_offset = bootloader_data_offset (LSB+0xd4), 256 bytes
     → DMEM 0 (the 84-byte boot descriptor). [A][D: post-ACR dumps show the descriptor
     byte-identical at DMEM 0]
4. **Tail**: byte DMEM 0x300 cleared; ACR ctx+0xec bit 2 checked (set → DMACTL=1 via the ctx
   path); **WPR header status = 6** written in both branches — status 6 does NOT prove the code
   was copied. [A]
5. **Second stage** (file 0x15d1): `vtlb 0` → CODE_INDEX = 0x01000000|(vtlb(0)&0xffff)<<8,
   writes the 5-word stub `bset $flags ie0/ie1/ie2; clear $r9; mov $s10 $r9; exit` over IMEM 0,
   clears 59 more words, `iowrs I[0xc0c] 0`, `bra 0` → PMU exits with interrupts enabled
   (CPUCTL 0x50, mailbox0 0). [A]

## 1b. Prepare experiment (2026-12-20 18:40, commit `35207a83`)

`pmu_gm200::acr_prepare` re-applies the sequence above host-side before `maxwell_pmu::start`
(8× FBIF 0xe6c field RMWs; 0x298/0x280..0x294/0xe70; SCTL 0x4000→0x7021 + one readback,
bit 14 required; 0x174 = 0x009f009f + readback, mismatch only rewrites 0x284=0x77; CPUCTL
0→0x40; 0x260=0x1ff; caller rewrites 0x280/0x284=0x47). It succeeded — and changed nothing:
PMU Load OK/state 2, CPUCTL 0x40 running post-load, then the same INIT timeout
(head/tail 0; DMEM 0..0x60 all-zero at timeout although `.data[0]=0xfe000ad0`;
DMEM 0x1408=03 03, 0x15fc=ff unchanged from the 07:30 run). Stub operand decode (envydis,
`pmu_stub_fuc5.asm`): `$xcbase`/`$xdbase` are descriptor code/data bases >>8 merged with
the high words; the `xdld` loop's 0x60000 constant is in SRC2 only — (0x60000+off)>>16 = 6
is the size field (256 B pages), ext_offset counts 0..data_size from `$xdbase<<8`. So the
stub's sources are correct; its copies do not land under the host-bound AS. The remaining
gap is the stub's `xcld`/`xdld` execution state (vTLB/FBIF windows), which our host-side
direct DMEM/IMEM writes do not reproduce.

## 2. Boot stub contract (image[0..0x200] at IMEM 0x5e00; BOOTVEC 0x5e00)

Reads the 84-byte descriptor at DMEM 0 (`loader_boot_descriptor` fields: +0x20 dma_context,
+0x24/+0x28 code u64, +0x2c code_offset, +0x30 code_size, +0x3c app_entry, +0x40/+0x44 data u64,
+0x48 data_size, +0x4c 1, +0x50 arguments). Sets `$xcbase = code_base>>8`, `$xdbase =
data_base>>8`, `$xtargets` from +0x20; copies code (code_size = 0x28ac bytes at image+0x200,
IMEM 0) page-by-page with `xcld` (each page mapped at VA = ext_offset), then data (0x194c bytes
→ DMEM 0) with `xdld`, then `call app_entry` (descriptor +0x3c = 0 → IMEM 0). [A]

Descriptor values observed on hardware [D]: code base 0x8a200 (= WPR primary 0x80000 + image
offset 0xa000 + app_start 0x200), data base 0xa6300 (= 0x8a200 + 0x1c100), code_size 0x28ac,
data_size 0x194c, args 0x9fd0, dma_context 0.

## 3. RTOS entry and INIT contract (gm204_pmu_fuc5.asm)

- Entry (IMEM 0): `mov $r0 0x9fc0; sethi $r0 0; mov $sp $r0; lcall 0x1638; exit`. [A]
- Main (IMEM 0x1638): reads HWCFG & 0x1ff; `vtlb 0x5e00` then invalidates TLB pages
  0..(HWCFG&0x1ff) (clears the stub's mappings); writes 0 at sp+7 (argv); `lcall 0x1280` (argv
  walker → IMEM 0x1168 vTLB walker: per-page `vtlb`, rejects PAs with bits 24-26 set unless the
  remap path via `lcall 0xcae` succeeds — 0xcae returns 1 iff **DMEM 0xf44 != 0** (a mutex);
  nonzero → walker returns −1 → main `exit`). After the walker: `lcall 0x290c`, status byte
  0x15fe = 0, 0x1d01/0x1e1b/0x1d1c, then idle with interrupts (`bset $flags $p0; sleep $p0`). [A]
- **Message queues are in DMEM on GM200-class** (PMU+0x58c clear → DMEM branch): the RTOS builds
  queue records with base 0x9600, element 0x80, span 0x100/0x800 (IMEM 0x4ba3); INIT is posted by
  advancing the head register I[0x4c8] (helpers at IMEM 0x2196-0x21b3 read/write I[0x4c8],
  I[0x4cc] and signal via SCRATCH0 I[0x40] = 0x40). Queue windows: 0x9600/0x9680/0x9700, pool
  0x9800 (matches `GM200_RTOS_LAYOUT`). [A]
- Host contract after Load (from `pmu-implementation-notes.md` §3/§4, V100 transcript, same body
  on GM200-class): Load does not wait for INIT; INIT is consumed by the first interrupt service
  pass. Host polls the PMU interrupt; `wait_for_init` semantics in `maxwell_pmu.rs`. [A]

## 4. Observed failure vs the contract (07:30 run)

The ACR completed its flow (WPR status 6, descriptor at DMEM 0 [D]) and our host-side bootstrap
re-applied descriptor + stub IMEM before Load; the stub ran (CPUCTL 0x40 → 0x50) but the RTOS
halted before posting INIT (head/tail 0, queue windows 0). DMEM 0x1408/0x1409 = 03 03 and
0x15fc = 0xff at timeout are **not RTOS .data content at any offset** (searched the whole .data
image; zero candidates) — they come from the ACR, the stub, RTOS runtime, or stale ACR-era DMEM.
The one stock step our bootstrap does not reproduce is the **ACR register-prepare sequence**
(SCTL 0x4000→0x7021+wait, CPUCTL 0→0x40, 0x118=0x1ff, 0x298/0x280..0x294, FBIF xfer config,
DMACTL=1). Our `pmu_falcon_reset` writes SCTL 0x3000 instead (stock ACR: 0x7021 with bit-14
wait), and nothing in our flow writes 0x10a118/0x10a298/0x10a280..0x10a294 or the FBIF xfer
config. The stub's xcld/xdld and the RTOS's on-demand loader run through those FBIF/xfer
registers, so the missing prepare is the leading root-cause candidate.

Corrections (review 2026-12-20): `gm200_devinit::pmu_falcon_reset` never touches 0x10a240 —
it writes PMU+0x048, +0x014, PMC_ENABLE, +0x040, +0x084; the 0x3000 seen in the journal is only
the stage 0x3e **readback** (adapter_start.rs:1990). So the fix must *add* the stock SCTL
0x4000 → 0x7021 + bit-14 wait; there is no existing SCTL write to replace. Also note the scope
limit of our host-side bootstrap: it writes the descriptor and the 0x200 stub directly through
DMEMC/DMEMD and CODE_INDEX/CODE (`maxwell_pmu.rs`), not through the ACR's xcld page-mapped
copies — so the loader-owned vTLB entries (PTE bits 24-26) the RTOS walker expects do not
exist in our flow; a register-prepare-only change may therefore still not let the stub finish
its copies.

## 5. Open items

- **Resolved by recursive-descent CFG** (`fuc5_cfg.py`, output `/tmp/opencode/acr_cfg2.txt`):
  the linear-sweep confusion was an entry-point model error, not a decoder error. Each helper is
  a clean function in its own entry context: 0x12ec (xfer-config RMW), 0x1170 (register read),
  0x11a8 (register write), 0x1264 (register table), 0x1433-equivalent prepare, 0x10de ctx init.
  All are directly called (0x5dc→0x11de/0x1533; 0x14dc/0x1484→0x1364); no indirect pointers
  exist in `gm204_acr_data.bin` or the image for these targets. Semantics:
  - 0x1170/0x11a8 take (ctx, kind, reg, [value]): kind 0 → `D[0x10000000|(ctx+8+reg)]`;
    kind 1 → `D[0x10000000|(ctx+0xc+reg)]`; kind 2 → direct falcon IO `I[reg]` (self only).
  - PMU ctx (0x11de init): +8 = 0x10a000, +0xc = 0x10ae00, +0x10/+0x14 = 0x174, +0x20 = 0,
    +0x28/+0x2c = 0x47, bytes +0x30..+0x33 = 1. ctx+0x18/+0x1c are never set and never read on
    the PMU path (kind-2 branches are taken everywhere) — those fields serve other falcons.
  - 0x12ec(ctx, kind=r11, field=r12, value=r13): PMU path (ctx+0x31 = 1) or ctx==0 with
    kind != 0 → RMW of IO 0xe6c field `field` (4 bits at `field*4`) = `value & 0xf`, via
    0x1170/0x11a8 kind 2. The prepare loop sets fields 0..7 = 1; the xfer helper calls it once
    per xfer with field/value from the argument block (region-scratch channel id).
  - 0x1364 table: flag = 2 for the PMU (ctx+0x32 = 1) → register = table[2i+1]. idx19 →
    0xe70 (the prepare writes 0x10ae70 = 0x47), idx15 → BOOTVEC 0x104, idx16 → 0x260
    (0x17b3 writes 0x10a260 = 0x1ff), idx17 → 0xc08, idx18 invalid (returns 9), idx20 →
    (0x6c, 0xe6c), idx21 → (0x24, 0xe6c).
  - Prepare (0x1533) PMU sequence, host BAR0 equivalents: 0x10ae6c fields 0..7 = 1;
    0x10a298 = 0x47; 0x10a240 = 0x4000; 0x10a100 = 0; 0x10a280/84/88/8c = 0x47;
    0x10a290/94 = 0x77; 0x10ae70 = 0x47; 0x10a240 = 0x7021 then **one** readback, bit 14 must
    be set (else return 8); 0x10a174 = 0x009f009f (HWCFG DMEM pages−1 duplicated in both
    16-bit halves) with readback verify (mismatch → 0x10a284 = 0x77); 0x10a100 = 0x40;
    0x10a260 = 0x1ff. After prepare the caller re-writes 0x10a280/0x10a284 = 0x47.
  - The FECS "kick" (D[0x10409a2c] |= 0x1000000; D[0x10409a20] update) lives only in the
    non-self wrapper 0x1261 (ctx+0x31 = 0, falcon id 2) — the PMU self path never executes it.
  - Remaining unknowns: values of the 0x700 region scratch (D[0x708]/D[0x70c] channel id used
    as the 0xe6c field/value by the xfer helper) and the code-xfer local destination computed
    from HWCFG pages (0x14c3 path when LSB field 11 bit 0 is clear, as for the PMU).
- Register names resolved from envytools `rnndb/falcon.xml` (GM204+ PMU):
  0x110 XFER_EXT_BASE (shr 8), 0x114 XFER_FALCON_ADDR, 0x118 XFER_CTRL (FULL/SEG/DIR/SIZE/PORT),
  0x11c XFER_EXT_ADDR (also code VA), 0x120 XFER_STATUS, 0x174 UNK174 (v5+, 2 regs; the ACR
  writes `((HWCFG_DMEM_PAGES-1) | (HWCFG_DMEM_PAGES-1)<<16)` = 0x009f009f — the DMEM 256-byte
  page mask, HWCFG bits 9:16 = 0xa0 pages), 0x240 SEC_MODE/SCTL (0=NS, 1=LS, 2=HS; GM204+).
  Still unnamed: 0x260, 0x280..0x294, 0x298, 0x6c, 0x70, 0x24, 0xc08, 0xe6c/0xe70 (FBIF block).
  The stock driver never touches these (its Load sequence is fully covered by
  `pmu_ls_start.rs`), so the ACR app is the only source for their semantics — writing them
  host-side without understanding them risks hanging the card.
- Whether the FECS "kick" (0x409a20/0x409a2c) is required for the PMU-only flow or is an ACR
  artifact of preparing all falcons through one code path.
- Whether the FECS "kick" (0x409a20/0x409a2c) is required for the PMU-only flow or is an ACR
  artifact of preparing all falcons through one code path.

## 6. RTOS init chain and the fuse-word precondition (resolved 2026-12-20)

Main calls `0x290c` after the argv walker; `0x290c` re-runs the walker on a built-in
15-byte argv `{1, 2, 0x19, 0}`, copies the 0x30-byte argument block to DMEM 0xf8c, then runs
~35 checked subsystem inits (any nonzero return → `exit` at file 0x2d2d). The unchecked-call
IMEM `0x316e` is the fuse check: `0x3201` returns `out = NOT(0x21c04 bit0)` gated on BAR0
`0x1373a0` bit 3 (else `exit` inside `0x1979`); `0x316e` exits unless
`out == extr(args.flags, 2)`. Our host always supplied flags bit 2 = 0 (the `fuse_slot_150`
stub returned NOT_SUPPORTED), so the RTOS exited there — after channel init had already
written DMEM 0x1408/0x1409 = 3 (that function is chain step ~5, file 0x3f9c).

Stock `_nv028946rm` (0x58db30) [A]: GPU+0x92b clear (broken/zero-FB property) → read
0x1373a0, read 0x21c04 via the +0x118 function with edx=0xff00003b; byte = (value == 0).
GM204 reads: 0x1373a0 = 0x0a (bit 3 set), 0x21c04 = 0 → byte 1 → args.flags bit 2 must be 1.

Implemented in `StartIo::fuse_slot_150` (commit `1b55e710`). Observed 19:05: INIT posted
(head 0x973c, tail 0x9700), all three bootstrap replies OK, FECS size query answered
(0x44700), nvidia-smi green. The bootstrap contract above is now observed end-to-end; the
next stall is channel/runlist bring-up (`0x20801702` poll loop, GP_PUT/GP_GET frozen),
which is outside this contract.
