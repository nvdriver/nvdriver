# OBJVOLT / INIT client-loop port (GV100 580.178.04)

Status: design + evidence. The fail-closed guard (`volt_groups=0`) is the
safe default; `volt_groups=1` is the experimental path. The 1380 unlock
requires this port.

## OEM order

INIT client loop (`_nv051847rm` -> `_nv051824rm`): `_nv053004rm(..., 0x2d)`,
then vtable +68 of every client at `PMU+0x18d8` (link `+0x88`, builder
`_nv050781rm`).

Commands 1-38 run inside the INIT interrupt pass:

| # | Engine | Surface(s) | Constructor |
|---|---|---|---|
| 1-4 | Perf | 0x1d1130, 0x1c0200, 0x1a23b0, 0x15a2a0 | `_nv050927rm`/`_nv050923rm`, `_nv051081rm`, `_nv060328rm`, `_nv060263rm` |
| 5 | ? | 0x1b6e0 | `_nv060134rm` |
| 6-9 | Pmgr | 0x1b0d0, 0x132b0, 0x203b0, 0x1bcf0 | `_nv053467rm`, `_nv053437rm`, `_nv051697rm`, `_nv053485rm` |
| 17-19 | OBJVOLT | 0x1e4b50, 0x1e5770, 0x1e5360 | `_nv060941rm`, `_nv060968rm`, `_nv060945rm` |

VOLT is only posted by `_nv060700rm` when `obj+0x152 == 1`; `_nv060808rm`
sets that after five constructors. `_nv060807rm` treats 0x56 as a non-fatal
fallback (groups skipped).

## PMGR group surfaces (from `_nv053467rm`/`_nv053437rm`/`_nv051697rm`/`_nv053485rm`)

Primary:

| Group | classId | offset | hdr | entry | fb size | constructor call |
|---|---|---|---|---|---|---|
| PWR_EQUATION | 0x26 | 0x1b0d0 | 0x10 | 0x30 | 0x610 | `_nv017931rm(0x10, ..., 0x30, 0x610)` |
| PWR_POLICY | 0x27 | 0x132b0 | 0x20 | 0x3f0 | 0x7e20 | `_nv017931rm(0x20, ..., 0x3f0, 0x7e20)` |
| PWR_DEVICE | 0x28 | 0x203b0 | 0x30 | 0x150 | 0x3240 | `_nv017931rm(0x30, ..., 0x150, 0x3240)` |
| PWR_CHANNEL | 0x29 | 0x1bcf0 | 0xa0 | 0x1e0 | 0x46c0 | `_nv017931rm(0xa0, ..., 0x1e0, 0x46c0)` |

Secondary surfaces (same constructors, `lVar+0xc0`):

- PWR_DEVICE: `0x10/0x60/0xe20`, `0x10/0x200/0x4220`
- PWR_POLICY: `0x10/0x240/0x4810`, `0x10/0x520/42000`
- PWR_CHANNEL: `0x70/2000/0x10890`, `0x80/0x13c0/0x286a0`
- PWR_EQUATION: none observed.

`_nv053467rm` (PWR_EQUATION) returns 0x56 through `_nv053468rm` for the
unsupported case and skips the surface; this is the same fallback pattern as
OBJVOLT.

## Existing assets

- `pmu_pmgr.rs`: unit/class IDs, primary surfaces, header writer
  (`write_boardobjgrp_e32_header`), `BOARDOBJ_GRP_CMD` and PMGR_LOAD RPC
  builders, VBIOS P[10]/P[15] parsers, power-monitor status.
- `pmu_volt.rs`: V/F law, P[20] parser (`ecnt.min(32)`), VOLT group
  header/entry writers, VOLT RPCs.
- `pmu_fbq.rs`: command transport, scratch copy into command memory and
  element, RXFAIL reasons, fail-fast.
- `pmu_bringup.rs`: `runtime_pmu_volt_init_and_scale`, `volt_groups` /
  `volt_early` opt-ins, guard.

## Missing

1. PMGR entry writers for all four groups (field layouts from the
   constructors; `pwr-dump.txt`), including the secondary surfaces.
2. Perf group constructors 1-4 and command 5; surfaces/entry layouts.
3. VBIOS P[20]/P[10]/P[15] table bytes threaded into the PMU bring-up.
4. INIT client-loop runner: `_nv053004rm(..., 0x2d)` then the client
   callbacks. `receive_init` currently holds `&mut Transport`; `init_done`
   cannot post. Split the transport borrow or return a command plan from
   `receive_init`.
5. Post Perf/Pmgr before VOLT, inside the INIT pass; then VOLT.

## Test plan

- Default `volt_groups=0`: unchanged; `VOLT skipped`, 1290.
- First `volt_groups=1` test only after the PMGR/Perf group payloads are
  implemented. Capture `dmesg -w` from before the first open and raise the
  ring buffer so a failure point is readable.
- On `414300ff dead0007`: cold power off only.

Evidence: `/home/master/analysis/ghidra-gv100/pwr-dump.txt`,
`client-dump.txt`, `volt-dump.txt`, `halt-dump.txt`.

## The entry writers are VBIOS-object driven, not static

`_nv053368rm` (PWR_DEVICE entry, called through the constructor's `+0xf0`):

- Returns `0x56` unless the VBIOS object `GPU+0x22e8` has `+0x5a0` set and
  `rm+0x2120` has `+0x84e` set.
- Calls `_nv017934rm(param_1, param_2)` for the base entry.
- Fills `entry+0xc`, `+0xd`, `+0xe`, `+0x10`, `+0x12`, `+0x14`, `+0x18`
  from the VBIOS object `+0xdd9..+0xe00`.
- Calls `_nv018053rm`; then, if `VBIOS+0xb58` exists, an indirect callback
  with `entry+0x2a30` and `_nv052695rm(5, VBIOS+0xe02)`.

`_nv053371rm` (another PWR_DEVICE callback) also branches on
`rm+0x2120+0x814` / `+0x483`, `_nv017945rm`, `_nv018051rm`, and the
`VBIOS+0xb58` callback at `+0x4010`.

So the missing code is not just four surface writers. It needs:

1. The VBIOS object (`GPU+0x22e8`) with P[10]/P[15]/P[20] fields at
   `+0x5a0`, `+0x890`, `+0x8aa`, `+0xb58`, `+0xdd9..+0xe00`.
2. The RM device object (`rm+0x2120`) flags `+0x814`, `+0x84e`, `+0x483`.
3. The base entry fill `_nv017934rm` and `_nv018053rm`/`_nv018051rm`.
4. The optional VBIOS callback at `+0xb58`.

That is the real size of the OBJVOLT/INIT port. The guard keeps the driver
stable at 1290 while this is built.

Evidence: `pwr-entry-dump.txt`, `pwr-dump.txt`.

## The VBIOS tables are not reachable from the PMU bring-up

`_nv053368rm` fills the PWR_DEVICE entry from the VBIOS object `GPU+0x22e8`
(`+0x5a0`, `+0x890`, `+0x8aa`, `+0xb58`, `+0xdd9..+0xe00`). Our tree has no
equivalent object on the PMU path:

- `devinit_bringup.rs` reads 256 KiB of PROM (`rom::PROM_BASE = 0x300000`)
  into a local `HeapBuf`, parses the devinit image, and drops the buffer.
- `gr_bringup::Loaded` carries only the GR golden regions.
  `GrReloadState.vbios` is `load::Overrides` (P0 boost overrides), not the
  P[10]/P[15]/P[20] tables.
- `pmu_bringup.rs` has no VBIOS field in `Parts`/`Start`; the PMU path never
  sees the P-bit tables.

So before the PMGR/VOLT entry writers can be correct, the port needs a
VBIOS-table layer:

1. Reuse the devinit PROM read (or a dedicated P-bit reader) and expose the
   P[10]/P[15]/P[20] table slices.
2. A `VbiosTables` model with the parsed `VbiosPwrDevice`,
   `VbiosPwrChannel`, `VbiosVoltDevice` entries.
3. Pass it into the PMU `Start`/`Parts` (or a read-only reference) so the
   PMGR/VOLT group builders can fill the entries from the board's tables.
4. Then the entry writers and the INIT loop.

This is the real foundation of the OBJVOLT/INIT port; it is larger than the
four surface writers and is the next code step.

## Perf group constructors (`perf-dump.txt`)

| Constructor | Primary surface (hdr/entry/size) | Notes |
|---|---|---|
| `_nv050927rm` | `0x10 / 0x420 / 0x8410` | Perf group 1 |
| `_nv050923rm` | `0x10 / 0x420 / 0x8410` | Perf group 2 |
| `_nv051081rm` | `0x40 / 0x110 / 0x10f30` | Perf group 3 |
| `_nv060328rm` | `0x30 / 0x1e0 / 0x1de50` + secondary `0x30 / 0x30 / 0x3000` | logs surface `0x1a23b0` |
| `_nv060263rm` | `0x110 / 0x90 / 0x48110` | Perf group 4 |
| `_nv060134rm` | `0x10 / 0x10 / 0x210` | command 5 |

The Perf entries are much larger than the VOLT ones (`0x420`, `0x110`,
`0x1e0`, `0x90`). The full port therefore needs the VBIOS object, the Perf
entry writers, the four PMGR entry writers, and the INIT loop.

Evidence: `perf-dump.txt`.

## The INIT hook is now implemented (2026-12-02 night)

`pmu_fbq::Io::init_done` now takes the transport explicitly:

```rust
fn init_done(&mut self, transport: &mut Transport) -> Result<(), NvStatus>;
```

`Transport::receive_init` calls `io.init_done(self)` after the bootstrap
message is acknowledged and the command-memory pool exists. `PmuIo`'s
implementation is the `_nv051824rm` hook: when `v100_p0_volt_uv != 0`,
`runtime_engines=1`, and `volt_groups=1`, it calls the existing VOLT group
post with that transport. The default `volt_groups=0` still logs
`VOLT skipped … keeping 1290`.

Why this placement: `_nv060700rm` posts VOLT only through `_nv053004rm`, the
INIT command-list scheduler, and only when `obj+0x152` is set. `_nv060808rm`
sets `+0x152` after five constructors (`_nv060704rm`, `_nv060971rm`,
`_nv060941rm`, `_nv060945rm`, `_nv060977rm`). Posting after `wait_init` is the
placement that halted the PMU at `PC 0x560`; the hook runs while the PMU is
still in the bootstrap message, which is where `_nv051824rm` runs. The five
constructors and the client list are not ported yet; the hook is the first
half, and the group payloads are the existing `_nv060941rm` / `_nv060945rm`
shapes.

## Real board tables (88.00.48.00.02)

The exact V100-PCIE-32GB image (`sha256 df2063e9...`, 334,336 bytes, "NVGIB",
BIT at `0xbb2`) has:

| table | PROM offset | header | entries | result |
|---|---|---|---|---|
| P[10] power devices | `0x32f9c` | `20 08 15 07` | 7 × 21 | 4 active (types 1,1,1,2; i2c 0,1,5,9) |
| P[15] power channels | — | — | — | absent on this board |
| P[20] VOLT devices | `0x33a40` | `10 0a 1c 04` | 4 × 28 | 2 active, step 5,000 µV |

`VbiosTables::from_rom` locates them by the parsers' own header validation
(`441345f`); the tests carry the exact bytes. The OEM's chain is
`_nv000257rm` → `_nv013044rm` (P[20], header format `"6b"`, entries `"2b1d"`)
and `_nv013045rm` (P[10]/P[15]). The next window should log the live PROM's
tables through `from_rom` before any group post.

## Next hardware window

1. Full gate green, module hash recorded.
2. `dmesg -w` from before the first open, ring buffer raised.
3. Load on GPU1 only, `runtime_engines=1 v100_p0_volt_uv=768750
   volt_groups=1` (the init hook posts inside INIT; `volt_early` stays 0).
4. If `414300ff dead0007`: cold power off only.
5. Success: `nvidia-smi` 1380 under load, ECC 0/0, no Xid; then restore.

## 2026-12-03 window: INIT hook + corrected entry still halt the PMU

First open on GPU1 (`0000:03:00.0`), module
`5d4baa7b745caa5eeb58bc92596ddc73d9281cf878859ece1c388bba63be8d38`,
`runtime_engines=1 v100_p0_volt_uv=768750 volt_groups=1`:

```
GV100 PMU CMDMEM gpu=0x00000300 present=1 blocks=64 largest_free=2048
PMU CMDSTEP gpu=0x00000300 unit=0xe func=0x0 step=16 status=0x65
GV100 PMU VOLT gpu=0x00000300 load=0xc0c0c065 get=0xc0 set=0xffff
    uv=718750->768750 period=160 vid0_pwm1=0x00000043->0x00000043
bringup note 414300ff dead0007
```

`load=0xc0c0c065` packs dev=0x65, rail=0xc0, pol=0xc0, load=0xc0. The
failure is in `execute_with_scratch_data` at step 16, before a PMU reply;
the later group/load calls see the transport already failed (`0xc0`). The
first open then found no devices and the ACR unload logged
`414300ff dead0007` — the PMU halted, same hazard as before. No stock
rebind and no warm reboot; cold power off at the rocker.

So the INIT-done placement and the corrected PWM entry are not sufficient:
the first `VOLT_DEVICE` group still halts the PMU. The remaining difference
from the OEM is the client loop/OBJVOLT object state (five constructors,
`_nv053004rm` command list, Perf/Pmgr clients), not the entry bytes or the
INIT timing alone.

Evidence: `/home/master/.cache/driver-qa/volt-window-20261203/`.
Post-boot: stock `580.178.04` must probe GPU1; then restart OSS120.

## 2026-12-03: the queue is not the difference

The OEM trace table in `pmu-implementation-notes.md` (rows 17-19) shows the
three OBJVOLT group posts are **LPQ**, `0x14` bytes each — the same
`Queue::Low` our VOLT calls use. `_nv052461rm` is the generic submit
(`rpc[4] = 0x1b`, zeroes `0xc..0xf`), and `_nv052463rm` is per-unit/function
accounting, not a queue selector. So `Queue::High` is not the fix.

The remaining difference is the **ordered INIT command list**: Perf 1-4,
command 5, Pmgr 6-9, ..., VOLT 17-19, driven by `_nv053004rm` across the PMU
init messages. `init_done` posts VOLT alone at the first message; the PMU's
init state is at command 1, so it never services the VOLT RPC (timeout 0x65)
and the teardown halts. The next port is the command list/scheduler: post the
Pmgr 6-9 group surfaces (class IDs and surfaces known) in order before VOLT,
then the Perf 1-4 groups, all inside the INIT handshake. No queue change.

## 2026-12-03: Perf/Pmgr INIT scaffold

`gpu::pmu_init_groups` now models commands 1-9 in OEM order: Perf 1-4
(unit `0x13`, classes `0x1c/0x1c/0x1b/0x19`, surfaces
`0x1d1130/0x1c0200/0x1a23b0/0x15a2a0`), command 5 (Pmgr class `0x2a`,
surface `0x1b6e0`) and Pmgr 6-9 (classes `0x26..0x29`, surfaces
`0x1b0d0/0x132b0/0x203b0/0x1bcf0`). `init_groups=1` (new opt-in, default 0)
makes `init_done` write their E32 headers to the super-surfaces and post the
`BOARDOBJ_GRP_CMD` RPCs on the LPQ in order, before the existing OBJVOLT
post. The entries are still empty; the VBIOS-driven entry writers are the
next REA.

Window plan: `dmesg -w` from before the first open, `init_groups=1` (with
`v100_p0_volt_uv=768750`), read the first `CMDSTEP`: status 0 or 0x56 means
the order is accepted/skipped; 0x1f or a timeout means the PMU still does
not service the queue at command 1. Add `volt_groups=1` only after the
first result. Module `cc45c65287e991ddb38969fc58e3f8204728526df0e5eb48288ff0f6032e2778`.

## 2026-12-03b window: ordered Perf/Pmgr list alone does not get the PMU

Module `cc45c652...`, GPU1 only, `init_groups=1 volt_groups=0
v100_p0_volt_uv=768750`. The first open did reach the INIT hook: command 1
(Perf, unit `0x13`, class `0x1c`, surface `0x1d1130`) was written and posted
on the LPQ, and the PMU did not reply before the transport deadline:

```
[4022.609575] PMU CMDSTEP gpu=0x00000300 unit=0x13 func=0x0 step=16 status=0x65
[4022.609581] PMU CMDSTEP gpu=0x00000300 unit=0x13 func=0x0 step=0  status=0x65
```

`step=16` is the wait result: `0x65` = `TIMEOUT`, i.e. the command was in the
queue and the PMU never serviced it. The transport then self-failed, so
commands 2-9 were not attempted. This is the timeout branch of the window
plan: the class/surface/queue/order are not the remaining difference; the
PMU's INIT command-list scheduler (`_nv053004rm(..., 0x2d)` and the client
notifications of `_nv051847rm`/`_nv051824rm`) is.

Teardown logged `414300ff dead0007`; module removed, GPU1 left unbound,
stock not rebound, no warm reboot. Cold power off required.

Evidence: `/home/master/.cache/driver-qa/volt-window-20261203b/`.

## 2026-12-03 online check (China first) and the no-halt refinement

Sources checked:

- Upstream `QuixiAI/nvdriver` issue **#353** (the full 7-comment thread). Comment 6
  (`Scottcjn`, V100-SXM2-32GB on a PCIe adapter) reports the PMU was running
  (CPUCTL `0x60`) before the post and halted (`0x50`) after; after the halt CUDA
  still ran and **a normal reboot brought stock back, no cold power-off**. Comment 2
  (this host) records the opposite: stock rebind failed until a cold power off.
  Comment 7 (`lotteryxp`) measures the 1290 path at -9% prefill vs stock.
- Upstream commits after 2026-12-02 (`23db150`, `f595d3b`, `afd40e8`, `a995d84`,
  ...) are Pascal P100/P104, VFIO harness, RMAPI caps and first-open verdict work.
  None touch OBJVOLT, the INIT client loop, or the halt handler.
- Chinese coverage: `aprilzz.com` (2026-12-01) states the requirement plainly:
  above 1290 MHz needs `NV_THERM_VID0_PWM_1` (`0x20344`, Priv Level 3) raised from
  the VBIOS boot voltage and the full PMU **VFE + THERM + CLK + VOLT** prerequisite
  bring-up; until then the driver caps. HotRepo and the media pieces repeat the
  same limitation. The Chinese VBIOS work (`scvxzf1/v100-vbios-research`,
  `duggasco/CMP100-210`) is a different path (devinit/PRI, no PMU VOLT).
- `QuixiAI/nvdriver` forks created 2026-12-03 are empty mirrors (same 71 MB tree,
  no divergence); no Chinese fork carries an OBJVOLT/INIT client-loop port.
- NVIDIA China forum (2024): V100 `nvidia-smi -r` on stock 535-560 caused hard
  reboots / "hardware not recognised"; 535.54.03 was the last clean reset path.
  Another reason not to use FLR/GPU reset as the recovery on this board.

Refinement from this window's log: the first Perf group timed out **without a halt
dump**. `504d0062` is `NOTE_EVENTS` (0), and `504d0063`/`504d0064`/`504d0066`
(the `halted()` dump) are absent. So the Perf group did not trap the PMU at PC
`0x560` the way the VOLT group did in #353. The synchronous `execute_with_scratch`
wait inside `init_done` deadlocks against the PMU's INIT gate: the PMU will not
service the LPQ until the init handshake completes, and the driver is blocking
inside that handshake waiting for the reply. The ACR unload then cannot run
(`414300ff dead0007`) because the init was torn down mid-flight.

Design consequence for the port: the group posts must be **batched through the
`_nv053004rm` INIT command list** (write the command memory/list, ring, return),
not synchronous LPQ round-trips from `init_done`. That also matches the OEM
client loop: `_nv053004rm(..., 0x2d)` returns before the client vtable +68 walk.

## 2026-12-03 command-list REA and the halt clear

Ghidra dump `analysis/ghidra-gv100/cmdlist-dump.txt` resolves the OEM
INIT machinery:

- `_nv053004rm` is **host-side init bookkeeping**, not a PMU queue: it
  tests/sets bits in a 0x40-command bitmap (`_nv017901rm` tests,
  `_nv017897rm` sets) while walking a chunk list with the
  `_nv042699rm`/`_nv042700rm`/`_nv042710rm`/`_nv042693rm` iterator.
  The iterator nodes carry a `+8` next pointer and a `+0x14` offset; the
  command payloads are the chunk buffers.
- `_nv051824rm` calls `_nv053004rm(0x2d)` and then walks the client list
  at `PMU+0x18d8` (link `+0x88`, vtable `+68`). The client callback
  posts the group commands. So the group posts are still required, but
  they happen with the client object state present.
- `_nv052441rm` is the command-element builder: it allocates
  `(request + 0x17 + scratch) & ~3` via `_nv052635rm`, stamps a sequence,
  fills the element, and submits. Our `execute_with_scratch_data` matches
  this shape; the remaining difference is the client/OBJVOLT state and
  the init command list, not the element layout.
- `_nv052476rm` (halt): `_nv052233rm(0,0)`, `_nv028526rm()`, then
  `_nv053912rm(0x10a100, 0, 2, 0)`. The last write is reproduced as the
  opt-in `pmu_halt_clear=1` in `PmuIo::halted()` (dump, read 0x10a100,
  write 0, re-read, notes `0x504d_0067/0068`). Default 0 keeps the
  report-only path; the exact width/sequence is not proven.

Conclusion: the next port is the client list + the five OBJVOLT
constructors and `+0x152`, not another queue, timing, or element change.

## 2026-12-03 constructor map (cmdlist-dump.txt)

`_nv060700rm` is a pure gate: `+0x152 == 0` returns 0; otherwise it
checks `+0x180`, `+0x158`/`+0x20` and `+0x420`, calls their vtable
functions, then `_nv053004rm`. It does not build entries.

| Constructor | Object | What it builds |
|---|---|---|
| `_nv060704rm` | - | `_nv051981rm` (small prerequisite) |
| `_nv060971rm` | - | the large VBIOS/ASIC table constructor |
| `_nv060941rm` | `+0x180` VOLT device | class `0x13`, unit `0x0e`, `_nv017931rm(0x10, obj+0xa8, 0x40, 0x810)`; reads `+0x160`/`+0x17a` ASIC data |
| `_nv060945rm` | `+0x420` VOLT rail | class `0x14`, unit `0x0e`, `_nv017931rm(0x10, obj+0xa8, 0x20, 0x410)` plus `(0x10, obj+0xc0, 0x60, 0xc10)`; reads `+0x400`/`+0x41a`/`+0x6a0` |
| `_nv060977rm` | fifth | checks `rm+0x2120` `+0x9ed`/`+0x9ee`; binds `rm+0x1e08` via `_nv060874rm` into `+0x6a8` |

`_nv060808rm` sets `+0x152 = 1` only after all five return 0. The port
therefore needs the ASIC tables/object graph (`_nv000275rm`,
`_nv000276rm`, `_nv018024rm`, `_nv060874rm`), not just a flag. The
direct group posts in `runtime_pmu_volt_init_and_scale` bypass that
state, which is why the PMU halts instead of evaluating the payload.

## 2026-12-03 constructor data dependencies (ctor-dump.txt)

- `_nv060971rm` is the **VBIOS table selector**: it reads the VBIOS
  object at `RSI+0x158`, checks `byte[0x2a0] == 3` or the ASIC entries
  at `+0x24`/`+0x26`, sets `+0x14f`, calls `_nv017883rm`/`_nv017897rm`
  (the command bitmap) and `_nv052999rm(obj+0x2c0, ...)`. It does not
  post a group.
- `_nv017931rm` builds the group descriptor at `obj+0xa8`: byte 0 = 0,
  `+2` = max(entry, minimum), `+4` = an argument word, `+8` = fb size,
  and `obj+0xa2` = a byte argument. The E32 header our
  `write_boardobjgrp_e32_header` emits is the next layer, not this
  helper.
- The five constructors therefore need the VBIOS object/ASIC tables
  (`_nv000275rm`, `_nv000276rm`, `_nv018024rm`) and the RM object graph.
  A direct flag or a richer entry struct cannot substitute for them.

The gated direct post remains fail-closed (`volt_groups=0`); the opt-in
halt clear is the only new runtime path in this build.

## 2026-12-03 SM70 expert read: unit vs class, and the task-stack caveat

The OEM constructors separate the RPC **unit** (`object+0xa0`) from the
**class** (`object+3` or the group class):

- PERF `_nv050927rm`: unit `0x13`, class `0x1c`.
- VOLT device `_nv060941rm`: unit `0x0e`, class `0x13`,
  `0x10` hdr / `0x40` entry / `0x810` fb.
- VOLT rail `_nv060968rm`: unit `0x0e`, class `0x12`, primary
  `0x20` / `0x50` / `0xa20`, secondary `0x10` / `0x60` / `0xc10`.
- VOLT policy `_nv060945rm`: unit `0x0e`, class `0x14`, primary
  `0x10` / `0x20` / `0x410`, secondary `0x10` / `0x60` / `0xc10`.
- PMGR `_nv053467rm`: unit `0x18`.

So the INIT scaffold's PERF unit `0x13` is the OEM unit, not a mistake.
`pmu_task_stack`'s `RM_PMU_UNIT_PERF = 0x09` is the VFE-side label, not
the PERF group unit; today that module only calls `mark_stage_loaded`
(no RPC), so it must not drive the INIT group port. The
`VFE -> THERM -> VOLT -> CLK -> PMGR -> PERF` order in that module is
also not the OEM order: the OEM runs the INIT client list
(`_nv053004rm(0x2d)` plus the client callbacks, Perf/Pmgr groups 1-9,
OBJVOLT 17-19).

The 1380 V/F chain on this board (VBIOS `88.00.48.00.02`, Performance
345/1380, P-State GPC 1230 / XBAR 1380 / SYS 1380, TGP 250 W, VFE slot14
1912) is a PMU state, not a VBIOS limit. `0x20324` bit 7 keeps the CPU
out of the VID duty; the stock driver reaches 1380 through the signed
VOLT unit tasks. The open path therefore needs the full OBJVOLT object
(primary **and** secondary `0xc10` surfaces) and the INIT client loop.
The driver currently writes only the primary surfaces; the secondary
rail/policy writers are the first missing code. Until they exist the
`+0x152` gate stays closed (`pmu_objvolt::evaluate(...).constructed ==
false`) and `volt_groups=0` remains the default.

## 2026-12-03 rail constructor/writer confirmation

`_nv060968rm` (Ghidra `0x6b3a6b0`) is the rail object that the five-step
list's `0x945` policy constructor follows:

- unit `obj+0xa0 = 0x0e`, class `+3 = 0x12`;
- `_nv017931rm(0x20, obj+0xa8, 0x50, 0xa20)` -> primary rail, surface
  `0x1e5770`; on failure the caller logs exactly `0x1e5770`;
- `_nv017931rm(0x10, obj+0xc0, 0x60, 0xc10)` -> secondary rail;
- vtable `PTR__nv016646rm`, callbacks `_nv016640rm`/`_nv016641rm` on the
  VBIOS object's `+0x30/+0x48`.

`_nv060766rm` fills the primary rail entry: `+4` dword from VBIOS
`+0x20`, `+8/+0xa/+0xc/+0x12/+0x14/+0x18` u16 from `+0x24..+0x34`,
`+0xe/+0xf/+0x10/+0x16/+0x1a` bytes from `+0x2a..+0x2c`, `+0x28` dword
from `+0x84`, `+0x32/+0x33` from `+0x88/+0x89`, and the three equation
indices at `+0x1c/+0x20/+0x24`. `_nv060764rm` adds `+0x40` u16 from
`+0x108`, `+0x42` byte from `+0x10a`, and `+0x38/+0x3c`.

So the primary constants are OEM-correct; the secondary `0x60` surface
is a distinct buffer that no current code writes. The `+0x152` gate is
the object/vtable state, and the post is `_nv053004rm` invoking those
callbacks. The next code is the secondary rail/policy writers plus the
client callback path, not a change to the primaries.

## 2026-12-03 VF-init entry: the missing step is the client loop

`_nv016598rm` (Ghidra `0x6b46b10`) is the OEM VF init and it is short:

    _nv060700rm(gpu, obj)      # the +0x152 gate: post the client groups
    _nv060702rm(gpu, obj)      # VOLT_LOAD
    _nv053004rm(...)           # the INIT client loop

The driver already does the first two (the three VOLT groups + `VOLT_LOAD`);
it never runs `_nv053004rm`. That is the missing executor.

`_nv052999rm` (`0x6756d70`) builds the command list the loop consumes: a node
whose `+0x18` is the VBIOS table, `+8` the count, `+0xc` the index, with the
bitmap helpers `_nv017887rm`/`_nv017889rm` and the AND at `_nv017882rm`
(0x40 bits); `_nv042699rm`/`_nv042710rm`/`_nv042693rm` walk the chunks and
the indirect callback executes each command. The VFE/THERM/CLK tables ride
this command list, not standalone group posts.

So the next port is `_nv053004rm` + `_nv052999rm` + the client list
(`_nv051824rm`, vtable +0x68 at `PMU+0x18d8`), then the five constructors and
the secondary `0xc10` surfaces. The VFE parser (`VfeLayout`), `BitPerfTables`
pointers and the 768,750 uV target are already in place.

## 2026-12-03 hardware result: 0xd6 at the first Perf group

Window on GPU1 with `init_groups=1` and the groups posted after `wait_init`:
the first Perf group (`unit=0x13 func=0 step=0`) returns `0xd6` (`0x80|0x56`,
PMU refused with object-not-constructed). So the direct BOARDOBJGRP post is
refused regardless of timing; the OEM posts through the INIT client loop
(`_nv053004rm`) after the OBJVOLT object graph exists (`+0x152` gate,
`_nv060700rm`). The order to port is:

1. the OBJVOLT constructors (`_nv000275rm`, `_nv000276rm`, `_nv018024rm`,
   `_nv060874rm`) and the `+0x152` object graph,
2. `_nv052999rm` (VBIOS command-list node: `+0x18` table, `+8` count,
   `+0xc` index) and the chunk walkers,
3. `_nv053004rm` (INIT client loop) driven from `PMU+0x18d8` (vtable `+0x68`),
4. then the VFE/THERM/CLK group commands ride the loop and the VOLT_LOAD.

The teardown again raised `414300ff dead0007`; GPU1 was left unbound, no
stock rebind, cold power off required.

## 2026-12-03 volt_probe: unit 0x0e halts on a read-only command

`volt_probe=1` issued `VOLT_RAIL_GET_VOLTAGE` (unit `0x0e`, func 4, no
BOARDOBJGRP, no scratch) immediately after `wait_init`. The PMU halted before
replying: `CMDSTEP unit=0xe func=0x4 step=64 status=0xd6` (`0x80|0x56` from
the halt handler), dump `504d0063=0x200`, `EXCI=0x11`, `PC=0xf70`. The same
transport had just serviced the ACR unit (`0x0a`) Falcon requests after
`wait_init`, so the LPQ path and envelope are sound; unit `0x0e` itself has
no constructed object, and the PMU takes an exception on dispatch.

Conclusion: no direct PMU unit command can be used as a shortcut. The order
is fixed by the OEM: the constructors (`_nv060941rm`/`_nv060968rm`/
`_nv060945rm`, which call `_nv000275rm` and register the group at the
super-surface offset `0x1e4b50`/`0x1e5770`/`0x1e5360` through
`_nv017931rm`), the `+0x152` gate, and the `_nv053004rm` INIT client loop
must exist before any VOLT RPC. The `+0x152` object graph is the gate, not a
formality.

Teardown again raised `41430076=1` + `414300ff dead0007`; GPU1 was left
unbound (no stock rebind), the fork module removed cleanly. Cold power off
required. Dmesg: `/home/master/.cache/driver-qa/dmesg-20261203-voltprobe.log`.

## 2026-12-03 handler REA: the constructors are driver-side; the client list posts

Dumping all 38 callers of the PMU submit (`_nv052461rm`, `0x6b75c60`) shows the
only VOLT-unit senders are:

| function | command |
|---|---|
| `_nv012207rm` | BOARDOBJGRP_SET (0x14 bytes, class at +0x10) |
| `_nv060702rm` | VOLT_LOAD (0x10 bytes, `0e 00 03`) |
| `_nv060974rm` | VOLT_SET_VOLTAGE (0xd8 bytes) |
| `_nv060973rm`, `_nv052614rm` | rail query/dump helpers |

The constructors (`_nv060704rm`, `_nv060971rm`, `_nv060941rm`, `_nv060945rm`,
`_nv060977rm`) call **no submit**. They build driver-side objects: `_nv016595rm`
returns `obj+0x170`, `_nv016570rm`/`_nv016569rm`/`_nv016571rm` are element
accessors (`0x38`/`0x0c`/`0x40` strides), `_nv017916rm` installs the vtable
handlers, `_nv017924rm`/`_nv017913rm` allocate the 0x100-byte client object,
and `_nv017931rm` stores `{slots, surface_offset, fb_bytes}` into the group
struct plus the function byte at `obj+0xa2`. `_nv017933rm` resolves the group
pointer as `object_base + group+4` (the `0x1e4b50`/`0x1e5360`/`0x1e5770` super-
surface offsets).

`_nv060941rm` (device) then runs `_nv052999rm` over the VBIOS rail table
(`rail+0x2c0`); `_nv060971rm` does the same for each rail. `_nv052999rm` builds
a command-list node (`_nv042687rm`, `+0x18` table, `+8` count, `+0xc` index,
`_nv017887rm`/`_nv017889rm` bitmaps, `_nv017882rm` AND) whose commands are
executed by the client loop `_nv053004rm` through the client vtable. So the
PMU-facing VFE/THERM state is created by **the client list**, after the
driver-side object exists. Our direct BOARDOBJGRP/GET bypasses that; the PMU
VOLT handler dereferences the absent VFE/THERM state and takes the EXCI 0x11
exception.

Port order, now backed by the handler set:
1. driver-side OBJVOLT object + vtables (`_nv017916rm` handler table is the
   reference), `+0x152` gate;
2. `_nv052999rm` command list from the `rail+0x2c0` VBIOS table (the VFE
   var/equ entries `VfeLayout` already parses);
3. `_nv053004rm` client loop over the `PMU+0x18d8` list (next pointer `+0x88`,
   vtable `+0x68`);
4. only then the VOLT groups, LOAD and SET (the existing writers).

## 2026-12-03 public cross-check

Checked the finding against public sources:

- **Unit `0x13` is PERF** — confirmed. The newer nvgpu PMU ABI defines
  `PMU_UNIT_PERF = 0x13`; the GB202 control-logic REA (loong0x00.com,
  2026-07-25) shows both the RM message bytes `00 13` and the converted
  Falcon queue header `{unit_id=0x13, size=0x10, ctrl=0, seq=0}`
  (`RM_FLCN_QUEUE_HDR` from the public R610 `flcnifcmn.h`). This matches the
  task-stack fix in `4d00624`.
- **Queue model** — confirmed. Nouveau `nvfw/pmu.h` has
  `NV_PMU_UNIT_INIT 0x07`, `NV_PMU_UNIT_ACR 0x0a`, and the init message
  carries `queue_info[5]` (size/offset/index) plus the sw-managed area;
  `nvkm/subdev/pmu/gm20b.c` initializes HPQ=0, LPQ=1, MSGQ=4 from it. The
  nvswitch `flcnqueue_fb_nvswitch.c` header states queues are always
  allocated in the **Super Surface in FB**.
- **Transport envelope** — consistent. Our `request[0]` queue/flags byte,
  `request[1]` unit and the command-element header mirror the public
  message → `RM_FLCN_QUEUE_HDR` conversion (unit moves to header byte 0).
- **Halt signature** — corroborated as a real PMU crash: a public RTX 2060
  "PMU HALTED" log shows `EXCI 0x11`, `CPUCTL 0x50`, `IRQSTAT 0x11` — the
  same values we read (`0x10a100 = 0x50`). Per the Falcon EXCI layout the
  value decodes as EXPC=0x11 / EXCAUSE=0 (TRAP0), not an instruction fault;
  the PC we log is a separate register (`0x10a20c`). Treat EXCI 0x11 as a
  firmware assertion/crash signature.
- **Not public**: `unit 0x0e = VOLT` (our evidence is the OEM constructor
  `obj+0xa0 = 0x0e` and the `0e 00 03` LOAD envelope), the driver-side
  constructor/client-list split, and the super-surface offsets
  `0x1e4b50/0x1e5360/0x1e5770`. Those remain OEM-REA facts.

The public data therefore supports the transport/unit model but does not
provide a shortcut around the OBJVOLT construction; the port order above
stands.

## 2026-12-03: the second surfaces are copy-out buffers, not missing writers

Disassembly of the three constructors settles what the "secondary" `0xc10`
surfaces are. Each group registers **two** descriptors with `_nv017931rm`:

| group | primary registration | copy-out registration |
|---|---|---|
| DEVICE `_nv060941rm` | `0x1e4b50`, hdr `0x10`, entry `0x40`, fb `0x810` | none |
| RAIL `_nv060968rm` | `0x1e5770`, hdr `0x20`, entry `0x50`, fb `0xa20` | `0x1e6da0`, hdr `0x10`, entry `0x60`, fb `0xc10` |
| POLICY `_nv060945rm` | `0x1e5360`, hdr `0x10`, entry `0x20`, fb `0x410` | `0x1e6190`, hdr `0x10`, entry `0x60`, fb `0xc10` |

`_nv017931rm(hdr, group, entry, fb)` stores `group+0 = 0`,
`group+2 = max(hdr, entry)`, `group+4 = surface_offset` (the first stack
argument: `0x1e4b50`/`0x1e5770`/`0x1e6da0`/`0x1e5360`/`0x1e6190`) and
`group+8 = fb_bytes`; the class is the byte the constructor stores at
`group+3` (`0x13`, `0x12`, `0x14`). The second descriptor is the
**copy-out** target, not a second group to fill: `_nv012207rm` takes the
`bCopyOut` flag, flushes the primary surface with `_nv052565rm(addr, size, 0)`
before `_nv052461rm`, and after the submit re-reads `param_1+4/+8` and calls
`_nv052565rm(..., 1)` to invalidate/read the copy-out region. `_nv060700rm`
passes `bCopyOut = 1` for all three posts.

So `pmu_objvolt::secondary_implemented() == false` was the wrong gate: there is
nothing for the driver to write in the secondaries. The `+0x152` construction
gate should require the five regions to be **mapped** in the super surface
(`0x207a00` covers them: policy `0x1e5360+0x410 = 0x1e5770`, rail
`0x1e5770+0xa20 = 0x1e6190`, policy copy-out `0x1e6190+0xc10 = 0x1e6da0`,
rail copy-out `0x1e6da0+0xc10 = 0x1e79b0`), plus the primary layouts and at
least one active VBIOS device. The RPC format our driver already sends is
right: `[0]=0`, `[1]=unit`, `[2]=function`, `[0x10]=class` (the class is
`group+3`; there is no copy-out byte in the RPC).

## 2026-12-03: the client list is a driver-side work queue

`_nv053004rm(list_id)` / `_nv053003rm(list_id)` are the **dequeue-and-run**
halves of a driver-side task queue, not a PMU client registry:

- `_nv052999rm(queue, task)` allocates a queue node (`_nv042687rm`), takes a
  0x40-bit slot bitmap, stores the task function pointer at node `+0x18`,
  enqueues it with `_nv042700rm` and registers the node in the bitmap at
  `client+0x48` with `_nv017882rm`.
- `_nv053004rm` walks the same nodes and calls `node+0x18` when the node's
  index reaches its count; `_nv053003rm` is the other half (it runs the
  full node and holds the result). `_nv051824rm` first drains the queued
  tasks, then walks the real client list at `PMU+0x18d8` and calls each
  client's `vtable+0x68`.

So the PMU never sees a "client list": the PMU-visible state is the group
surfaces plus the RPCs the tasks and constructors issue. `_nv016598rm`
(`GpuPrereqInit(bLoad)`) is the exact order: `_nv060700rm` posts the three
VOLT groups, `_nv060702rm` issues `VOLT_LOAD`, then `_nv053004rm` runs the
queued init tasks. Porting the queue machinery is therefore optional; the
mandatory work is the **surface contents** (VBIOS-driven entry writers) and
the placement.

Placement: `_nv051824rm` runs from the INIT interrupt pass, i.e. from
`receive_init` after the bootstrap message is consumed and `ready` is set.
Our `Io::init_done` hook is that exact point, but it currently does nothing
for VOLT (the earlier attempt predates the `init_done(transport)` signature
and timed out on the first Perf group). The post-`wait_init` and post-FECS
placements have been tried and halt at `PC 0x560`; the in-INIT-message
placement is the only OEM-supported one not yet exercised with the fixed
signature. Next window: `v100_p0_volt_uv=768750 volt_groups=1 volt_init=1`
(and separately `volt_probe=1`) to compare the in-message post against the
read-only probe.

## Why the P0-table path cannot substitute for VOLT

`gv100_p0_boost::cap_gpc_ndiv` already has a stock-point opt-in
(`voyager_stock_turbo`), but `pmu_bringup` refuses it when
`VID0_PRIV_LEVEL_MASK` (`0x20324`) reports the Level-3 lock: on this board
the value is `0x8f`, so the CPU VID-duty write is dropped by hardware and
1380 MHz would run at the 718750 uV boot point. The check is
`vid_writes_locked(priv)` -> the stock-turbo branch is skipped, not just
logged. So the 1380 point needs the PMU VOLT overlay; there is no
software-only substitute.

### `volt_init` (added 2026-12-03)

`pmu_bringup::PmuIo::init_done` now runs the three VOLT group posts,
`VOLT_LOAD` and the GET/SET sequence when `volt_groups=1 volt_init=1` (and
`runtime_engines=1`, `v100_p0_volt_uv != 0`). This is the `_nv051824rm` /
`_nv016598rm` placement: `receive_init` has consumed the bootstrap message
and set `ready`, so `execute` is legal on the same transport. The
`volt_attempted` flag keeps the later post-`wait_init`/post-FECS copies from
running a second time. The group surfaces are bounds-checked against
`fixed.surface_bytes` before the first post (all five `_nv017931rm`
registrations must fit), and each of the six surface writes now aborts the
VOLT path with a CMDSTEP `0x21..0x26` entry instead of being ignored.

Next window (single variable against the #353 halt): `v100_p0_volt_uv=768750
volt_groups=1 volt_init=1 runtime_engines=1`, first open through
`tools/rmapi_namespace_launcher.py` + `nvidia-smi`, `dmesg` captured from
before the open. A success shows `PMU CMDSTEP` statuses `0` and a
`pwm_before -> pwm_after` duty change; a halt shows the group's CMDSTEP
`0xd6` plus the EXCI/PC dump, and `414300ff` decides the rollback.

## 2026-12-03 HW window: in-INIT post does not halt, it times out

First open of `nvidia_rs` `2db8e074...` on GPU1 (`03:00.0`) with
`v100_p0_volt_uv=768750 volt_groups=1 volt_init=1 runtime_engines=1`,
route stopped, stock holders (`nvidia-persistenced`, netdata) stopped
first. The full log is `/home/master/.cache/driver-qa/dmesg-20261203-voltinit.log`.

The VOLT group post ran from `init_done` and returned:

```
PMU CMDSTEP gpu=0x00000300 unit=0xe func=0x0 step=16 status=0x65
GV100 PMU VOLT gpu=0x00000300 load=0xc0c0c065 get=0xc0 set=0xffff uv=718750->768750 period=160 vid0_pwm1=0x00000043->0x00000043
```

`0x65` is `pmu_fbq::TIMEOUT`, not a PMU halt (the `0x56`/EXCI path): the
DEVICE group was posted, the PMU did not service it within the
`fixed.default_us` interval, `execute_with_scratch_data` marked the
transport failed (step 16), and the rest of the sequence read `0xc0`.
There is **no** `504d0063/64/66` dump: this placement avoided the halt.
The teardown then raised `414300ff dead0007` (ACR regions still set)
because the failed transport skipped the ACR unload, so the GPU must be
cold power cycled per the standing rule.

Next fix: the INIT-time post needs a longer wait than the default
timeout (the OEM's `_nv052461rm` caller resumes the PMU with its own
interval) and a TIMEOUT that does not poison the transport. Test with a
`volt_timeout_us` override around the in-INIT post, then re-check whether
the DEVICE group replies `0`.

## Second HW window: 2 s wait still times out; the PMU does not service LPQ

Fresh cold boot, same window, `volt_wait_us=2000000`:

```
PMU CMDSTEP gpu=0x00000300 unit=0xe func=0x0 step=16 status=0x65
GV100 PMU VOLT ... load=0xc0c0c065 get=0xc0 set=0xffff ... vid0_pwm1=0x43->0x43
```

The DEVICE post was still not serviced after 2 s (the sequence took ~3 s
from first open to the VOLT line). So the problem is not the interval: the
PMU is not consuming LPQ commands posted from `init_done`. ACR commands on
the same transport work, but those run before the INIT message.

The OEM's INIT interrupt handler `_nv051847rm` does five things before
`_nv051824rm` (the client list):

1. `_nv052268rm` flushes 0x34 bytes at super-surface `0x10610`, checks the
   `0xa7c66ad2` build-identification magic and copies 16 bytes from
   `0x10614` (`_nv052695rm(0x10, ...)`).
2. `_nv059880rm` stores the 0x14-byte build record at driver `+0x16c4`.
3. `_nv052414rm`/`_nv052416rm` initialize the three queue descriptors at
   `[obj+0x610]+0x48 + {0, 0xd0, 0x1a0}` from the INIT message (`+0x10`,
   `+0x12`, `+0x18`; `_nv028633rm` sets `size>>1` and the callbacks,
   `_nv028635rm` the reset form).
4. `_nv052431rm(message+0x1e, message+0x1c)` initializes the sw-managed
   area (`_nv052004rm`: 32-byte alignment, max 0x1020 bytes, 0xff table).
5. only then `_nv051824rm`.

`receive_init` currently reads the two build fields at `0x10624`/`0x10634`
and sets `ready`, without the magic check, the queue descriptors or the
sw-managed area. Posting the VOLT groups before those steps is the
remaining difference from the OEM, and the likely reason the PMU's
command processor is not running yet. Next port step: `_nv051847rm`'s
1-4 before `init_done` (log the INIT message bytes and the `0x10610`
magic first).

## Fourth window: the in-INIT halt is the firmware's own exit path

The timeout probe now reads the PMU's own state on steps 15/16. Result on
GPU1 with `volt_groups=1 volt_init=1 volt_wait_us=2000000`:

```
504d00b0 00000051   IRQSTAT (halt | external error | message)
504d00b1 00000050   CPUCTL  (halted)
504d00b2 00000001   MSGQ head
504d00b3 00000001   MSGQ tail
504d00b6 00000000   build-magic wait (us)
504d00b7 a7c66ad2   build magic at surface 0x10610 (present)
504d00b8 00000011   EXCI 0x11
504d00b9 00000000   DBG
504d00ba 00000560   PC through ICD 0x0e
504d00bb 00025d86   PC through ICD 0x15
```

This matches the public V100-SXM2 data point (Scottcjn, issue #353)
exactly. So the in-INIT placement does **not** avoid the halt: it only hid
it, because `pmu_level::interrupt_pass` samples PMC only and the
transport's `interrupt_entry` is unset in this phase, so `io.halted()`
never ran. The DEVICE group is the trigger on both boards.

The PMU LS image is local: `gv100.fw` record 66 (`desc 0x114f6f8`, bundle
`0x1143718`, tag `0x23`, 288,512 bytes decoded, raw DEFLATE). Envydis
(`-m falcon -V fuc5 -b 0 -i`) disassembles it at base 0 (the reset stub is
`mov $r0 0x5e00; mov $sp $r0; lcall 0x5e10`). At the reported PC:

```
00025d80: ld b8 $r9 D[$r12]
00025d82: bra b8 $r9 0x2 e 0x25d9a
00025d86: cmp b8 $r9 0x2
00025d89: bra b 0x25da4
...
00025da4: exit
```

`exit` is the Falcon halt instruction. The routine exits when the state
byte at `[$r12]` is not `2`; the `cmp` at 0x25d86 is the fall-through. This
is a firmware-controlled fatal/exit path, not an instruction fault, and
TRAP0 is how the halt is reported. The next target is the byte at `$r12`
(which structure the parser is reading) and why the VOLT group leaves it
other than 2. The magic/build handshake is not the gate: it was present
(waited 0) and the build record was read.

Cold power cycle required again (`414300ff dead0007`).

## Old-driver REA (first Linux / first Windows), 2026-12-03

All from NVIDIA's own archive over HTTPS; each `.run` passed its embedded
`--check` (md5/checksums), so the files are unmodified.

| artifact | source | sha256 |
|---|---|---|
| Linux 384.81 (Tesla, first Volta branch) | `us.download.nvidia.com/tesla/384.81/` | `13defb76...` |
| Linux 470.256.02 (last pre-580 branch) | `download.nvidia.com/XFree86/.../470.256.02/` | `d6451862...` |
| Windows 411.82 (Tesla) | `us.download.nvidia.com/tesla/411.82/` | `f9c2d433...` |

Both Linux objects are `not stripped` (36,086 and 41,397 `_nv...rm`
symbols) and carry the 384/411-era RM.

Findings:

- 384.81 has the **same PMU handshake** as 580: the `0xa7c66ad2` build
  magic at surface `0x10610` (`_nv007305rm` reads it, `_nv007296rm` is the
  message/queue dispatcher), the `0x207a00` surface size immediate, and
  the four PMGR group offsets (`0x203b0`, `0x1bcf0`, `0x132b0`, `0x1b0d0`).
- 384.81 has **none** of the 580 VOLT registrations (`0x1e4b50`,
  `0x1e5360`, `0x1e5770`, `0x1e6da0`, `0x1e6190`). 470.256.02 likewise
  lacks all five and the `0x207a00` size. The 580 OBJVOLT group layout is
  specific to the 580 PMU ucode generation, not a longstanding ABI.
- Windows 411.82 `nvlddmkm.sys` (extracted from the signed installer,
  `7z t` clean) also carries `0xa7c66ad2` but not the 580 offsets. Its
  CodeView PDB (`d9250f06db4e43068fd6ccdb7a9d635e`, age 1,
  `...\r400_00\...\nvlddmkm.pdb`) is not on the Microsoft symbol server
  (404), and the image is stripped of RM names.

So the older host code cannot supply a transplantable VOLT sequence: the
group layout moved with the ucode. The 580 constructor REA remains the
source. The actionable difference is the **nine Perf/PMGR groups stock
posts before VOLT** (PR #405's VBIOS-built tables): our windows posted
VOLT without them, and the PMU's VOLT handler may need that state. Next:
port the PR #405 generator, post the nine groups in OEM order, then VOLT.

## PR #405 merged: nine VBIOS groups before VOLT (2026-12-03)

`a8b7cec` merges `gv100-pmu-power-136` (cdb9cd0 + d1a1849): a new
`gv100_pmu_tables.rs` builds the nine stock PERF/PMGR groups from the
card's own VBIOS (verified against a captured stock super-surface in the
PR's tests), and the kernel captures the VBIOS before PMU start.

Conflict resolution kept both features:
- `volt_init` / `volt_wait_us` / the timeout probe and `init_done` path
  stay as before.
- When `v100_pmu_power=1`, `init_done` now calls
  `runtime_pmu_power_bringup(self)` **after** the build-magic check and
  **before** `runtime_pmu_volt_init_and_scale`. That is the OEM order:
  INIT commands 1-9 (Perf VFE vars/equations, vpstates, pstates;
  PMGR I2C/equation/sensor/device/policy) then 17-19 (VOLT).
- The PR's later post-FECS call takes `pmu_vbios` (already taken in
  `init_done`) and returns, so nothing is posted twice.

`pmu_built_sequence` logs each command at stage 4 (number, status,
CPUCTL) and, on a halt, the ICD 0x15/0x14/0xe values, so one window names
the rejected group and its PC.

Next window: `v100_p0_volt_uv=768750 volt_groups=1 volt_init=1
volt_wait_us=2000000 v100_pmu_power=1 runtime_engines=1`. Success is
stage-4 statuses 0 for commands 1-9 followed by the DEVICE/RAIL/POLICY
posts returning 0 and a duty change; a halt names the first rejected
group. Then cold power off if `414300ff dead0007`.

## Window 6: seven of nine groups accepted; PWR_DEVICE (class 0x28) faults

`v100_pmu_power=1 volt_groups=1 volt_init=1 volt_wait_us=2000000` on the
merged `4db116e6...` module:

```
stage=2 a=0x83ff b=0x7          PWR_DEVICE shape (mask 0x83ff, 7 sub)
stage=4 a=1..7 b=0 c=0x60       groups 1-7: status 0, CPUCTL running
stage=4 a=8 b=0x65 c=0x50       group 8 (0x28 PWR_DEVICE): timeout, halted
CMDSTEP unit=0x18 func=0 status=0x65
EXCI=0x01017b85 DBG=0 PC(0x0e)=0x2 PC(0x15)=0xa7e; stage=6 PC=0xa7e SP=0x2a34 r14=2
```

So the VBIOS-built Perf/VFE groups (1-4), the I2C group (5), the power
equation (6) and the sensor set (7) are all accepted by the PMU. The halt
moved to the **PWR_DEVICE** group on this V100-PCIE-32GB; its 0xa7e is a
linked-list pointer load (`ld b32 $r15 D[$r10+0x10]` ; `lbra 0x999`) in the
PMU's derived-device walk, and EXCI is no longer TRAP0. The builder was
byte-matched on a V100-SXM2-16GB (88.00.4F.00.09); this board's P[10]
(type-2 derived device) produces a group the PMU cannot walk.

VOLT never ran. For the 1380 goal the PMGR device/policy groups are not
needed: next post groups 1-7 as the VFE/PMGR prerequisite and skip 8-9
(new `v100_pmu_groups=7` limit), then the three VOLT groups. If VOLT is
accepted, the remaining PWR_DEVICE generator bug is a #136 power issue,
not a voltage blocker.

## Window 7: groups 1-7 accepted, VOLT still exits; the 0x02 type byte

With `v100_pmu_groups=7` the seven VFE/PMGR prerequisite groups all
returned status 0 (CPUCTL `0x60`), then the first VOLT DEVICE post still
exited at the same `0x560`/`0x25d86` check (EXCI `0x11`). So the VFE/PMGR
groups are necessary but not sufficient: the byte the VOLT handler tests
against `2` is part of the VOLT object itself.

The VBIOS P[27] entry used by the device writer begins `02 00 80 00 ...`
(`VbiosVoltConfig::gv100_v100_pcie` comment), and `_nv018078rm` copies
the entry's super.type from the VBIOS object, not a `0x03` constant.
`write_volt_device_pwm_entry` hardcodes `buf[0] = 0x03`. The firmware
check at 0x25d80 is `byte == 2 -> continue, else exit`; changing the
device super.type to `0x02` is the next one-byte test.

## ICD map correction and the r12 probe (2026-12-03)

The Falcon ICD index map (TSEC docs, same core): `0x00-0x0f` are r0-r15,
`0x10` IV0, `0x11` IV1, `0x13` EV, `0x14` SP, `0x15` PC, `0x16` IMB,
`0x17` DMB, `0x18` CSW, `0x19` CCR, `0x1a` SEC, `0x1b` CTX, `0x1c` EXCI,
`0x1d-0x1f` SEC1/IMB1/DMB1. So the old "PC through ICD 0x0e = 0x560"
was actually **r14**; the real halt PC is the 0x15 value 0x25d86. The
OEM's own `_nv052476rm` writes `0x0e08`, i.e. it reads r14, not the PC;
Scottcjn's 0x15 read is the PC.

Probe on the VOLT halt:

```
r12 (ICD 0x0c)   = 0x00000528
[0x528] via DMEM = 0x00000102   (low byte 0x02)
```

The handler at 0x25d80 loads the byte at [$r12] and branches to continue
when it is 2. r12=0x528 with byte 2 should continue, yet the PC is the
0x25d86 fall-through, so either the handler's r12 at fault time is not
the halted r12, or the DMEM port needs the DMB base (ICD 0x17) added /
a word-scaled address. Next probe would read DMB and DMB+r12; the
reliable alternative is the stock VOLT bytes from the #136 dump offer.

## ROM anchor for the 1380 point (2026-12-04)

Searching the valid 256 KiB image of the live VBIOS (`88.00.48.00.02`, sha
`5fc8f90e...`) for the u32 values in the 1380 neighbourhood gives exactly one
hit in the whole image:

| value | occurrences | offset |
|---|---|---|
| 775000 | 1 | `0x32f64` |
| 781250 | 0 | — |
| 768750 | 0 | — |
| 718750 | 0 | — |
| 737500 | 0 | — |
| 650000 | 0 | — |

`0x32f64` sits in the VFE 3.0 fixed-point block: after P[10] (`0x3259c`,
tag `0x20`, 7 x `0x15`, ends `0x32637`) and P[11] (`0x3298a`, tag `0x30`,
20 x `0x36`, ends `0x32de9`), before P[18] (`0x330f4`). Its neighbours are
Q12 `0x1000` constants and `ffff` sentinels, so it is a fixed-point constant,
not a per-point table entry. The idle 1380 rail (775,000 uV) is therefore in
the ROM; the loaded 781,250 uV is not, which matches the live observation
that the loaded point is one 6,250 uV VID step applied by the PMU.

`pmu_volt::P0_1380_IDLE_UV` and `P0_1380_LOADED_UV` pin both points, and
`target_volt_uv_for_ndiv(184)` equals the loaded one.
