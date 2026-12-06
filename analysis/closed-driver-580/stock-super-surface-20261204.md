# Stock super-surface read-back (2026-12-04)

Read-only capture of the stock 580.178.04 PMU super-surface on both
V100-PCIE-32GB cards, without a kernel module, mmiotrace or kprobes.

## Method

`mmap(/sys/bus/pci/devices/<bdf>/resource3, PROT_READ, offset=0x8000,
length=0x207a00)` and copy. `resource3` is BAR2; the super-surface base is
`0x8000`. The read is passive: the stock driver has already written the
groups, and nothing writes back.

| card | BDF | sha256 | 1380 curve point |
|---|---|---|---|
| GPU0 | `0000:02:00.0` | `a38cc9f6c5f6fb5ed236771569c6d15cb83a3c7f1dfea23f1dd38341f46fe5ea` | entry 52: 1387 MHz, 775,000 uV |
| GPU1 | `0000:03:00.0` | `3fd605ec3f8b441218e6c39f5d42089ed382a7fcb3a18893aa3ba755ec4cd29c` | entry 53: 1387 MHz, 781,250 uV |

The binary stays local under `analysis/vbios/`; no stock bytes are committed.

## Group headers

Every group is an E32 header: `[0]` type/format byte, `[1]` subtype byte,
`[2]` class, `[3]` 0, `u16` count at `+4`, `u16` at `+6`, `u32` object mask
at `+8`, `u32` payload pointer at `+0xc`. The `[0]`/`[1]` pair is **not**
constant `01 ff`:

| class | surface | `+0/+1` | count | mask | ptr |
|---|---|---|---:|---|---|
| PERF 0x1c | `0x1d1130` | `01 04` | 4 | `0x8` | `0x1030a` |
| PERF 0x1b | `0x1c0200` | `02 03` | 10 | `0x3ff` | 0 |
| PERF 0x19 | `0x1a23b0` | `02 ff` | 15 | `0x7fff` | 0 |
| PERF 0x1a | `0x15a2a0` | `05 ff` | 42 | `0xfffffffd` | `0x3ff` |
| PMGR 0x2a | `0x01b6e0` | `01 ff` | 15 | `0x402f` | 0 |
| PMGR 0x26 | `0x01b0d0` | `01 ff` | 3 | `0x7` | 0 |
| PMGR 0x27 | `0x0132b0` | `01 ff` | 7 | `0x4b` | 1 |
| PMGR 0x28 | `0x0203b0` | `01 ff` | 16 | `0x83ff` | 2 |
| PMGR 0x29 | `0x01bcf0` | `01 ff` | 16 | `0x819f` | `0x10130` |
| VOLT 0x13 | `0x1e4b50` | `01 ff` | 1 | 1 | 0 |
| VOLT 0x12 | `0x1e5770` | `01 ff` | 1 | 1 | 0 |
| VOLT 0x14 | `0x1e5360` | `01 ff` | 1 | 1 | 0 |
| THERM 0x25 | `0x3c8c0` | `01 ff` | 1 | 1 | `0x1a5e0` |
| THERM 0x22 | `0x3c4b0` | `01 01` | 16 | `0xfa7f` | 0 |
| THERM 0x23 | `0x394b0` | `02 01` | 29 | `0x1f7c3fff` | 0 |
| THERM 0x24 | `0x3cae0` | `01 ff` | 2 | `0x3` | 0 |
| CLK 1 | `0x79d30` | `01 ff` | 10 | `0x3ff` | `0xbf` |
| CLK 2 | `0x7f3f0` | `02 ff` | 23 | `0x7fffff` | 0 |
| CLK 3 | `0x79500` | `01 03` | 7 | `0x7f` | 1 |
| CLK 4 | `0x7ebc0` | `01 01` | 9 | `0x1ff` | `0x1c1` |
| CLK 5 | `0x8a370` | `05 ff` | 132 | `0xffffffff` | `0xffffffff` |
| CLK 6 | `0x7cfa0` | `01 ff` | 9 | `0x1ff` | `0x64` |

The class-0x25 header matches the earlier stock-INIT capture exactly
(`01 ff 25 00 01 00 00 00 01 00 00 00 e0 a5 01 00`). The other classes prove
that `write_boardobjgrp_e32_header`'s fixed `01 ff` is only correct for the
0xff subtypes; the `[0]/[1]` pair is per class and must come from the
constructor, not a constant.

## Class-5 V/F curve (the 1380 truth)

The class-5 copy-out at `0xb8c50` is live PMU data: a `0x110` header
(`05 ff 05 00 84 00 00 00 ff ff ff ff ... 0f 00 00 00`), then **132 entries
of `0xa0` bytes**. Entry fields used here: type at `+0`, frequency MHz at
`+0xc`, voltage uV at `+0x10`.

- Entries 0-127: type 3, the NAFLL curve on the 6.25 mV grid from 450,000 uV;
  frequency rises from 405 MHz.
- Entries 128-131: type 2, the four fixed domains. These are per-card too:
  GPU0 `877 @ 700,000`, `810 @ 643,750`, `1080 @ 687,500`, `1325 @ 768,750`;
  GPU1 `877 @ 700,000`, `810 @ 650,000`, `1080 @ 700,000`, `1325 @ 775,000`.
- The stock driver selects the **lowest grid point whose frequency reaches
  the target**:
  - GPU0: 1380 -> entry 52 = 1387 MHz, **775,000 uV**;
  - GPU1: 1380 -> entry 53 = 1387 MHz, **781,250 uV** (one 6.25 mV step up).
- First point reaching 1530: GPU0 entry 63 = 1537 MHz, 843,750 uV;
  GPU1 entry 64 = 1530 MHz, 850,000 uV.

The NAFLL grid is also per-card. Both start at 405 MHz / 450,000 uV and share
the 6.25 mV step, but the frequency a step is rated for moves by 15-22 MHz
between the two cards, and not by a constant:

| entry | GPU0 | GPU1 |
|---|---|---|
| 48 | 1327 @ 750,000 | 1305 @ 750,000 |
| 51 | 1372 @ 768,750 | 1350 @ 768,750 |
| 52 | 1387 @ 775,000 | 1372 @ 775,000 |
| 53 | 1402 @ 781,250 | 1387 @ 781,250 |
| 54 | 1417 @ 787,500 | 1402 @ 787,500 |
| 55 | 1432 @ 793,750 | 1410 @ 793,750 |

The class-5 table is therefore per-part: both the fixed domains and the NAFLL
grid carry a card-specific frequency-to-voltage mapping, so a 1380 target can
land on different entries (and different voltages) on identical SKUs. It also
explains why the ROM has one `775000` constant but no `781250`: the ROM
carries the ladder, the mapping lives in the PMU curve. The live rail read
(775,000 idle / 781,250 loaded at 1380) sits on the same ladder and moves with
load, matching the `#353` field report's per-part behavior.

## Consequences

1. The V/F target is a **runtime curve lookup**, not a static table point;
   the driver must read the class-5 copy-out (or its own curve) and pick the
   lowest point `>= target`, not extrapolate NDIV linearly.
2. `write_boardobjgrp_e32_header`'s `01 ff` is a per-class field; the nine
   group emitters need the constructor's `[0]/[1]` bytes.
3. The class-5 copy-out at `0xb8c50` is the oracle for the 1380 rail on this
   board; the capture is read-only and repeatable.

## Fresh INIT capture (2026-12-04, hardware window)

A module reload (`nvidia` unloaded/reloaded, first open via `nvidia-smi`)
followed by an immediate read-only capture gives the fresh INIT state:

| card | sha256 |
|---|---|
| GPU0 | `8e25681a2bc0e455b414b49f0d7648f195c04fd6e26843ea22be954fe67e191d` |
| GPU1 | `c0afa2da4d2360291e75535df6dc6228d31d7f22aa6807b8807d51fbb84e8c1f` |

The 22 group headers are identical to the post-INIT capture, including the
non-`ff` subtypes (`01 04` for PERF 0x1c, `02 03` for 0x1b, `02 ff` for
0x19, `05 ff` for 0x1a, `01 01` for THERM 0x22, `02 01` for 0x23, `01 03`
for CLK 3, `01 01` for CLK 4, `05 ff` for CLK 5). A second capture two
seconds later has most groups zeroed, so the super-surface is transient
after INIT: the immediate capture is the source, not a later sample.

The nine `GROUPS` emitters now carry that per-class `[0]/[1]` pair.
