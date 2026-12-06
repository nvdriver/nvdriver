# GV100 PMU VOLT — what the 580.178.04 REA actually shows

Date: 2026-12-02. Scope: why `v100_p0_volt_uv` returns `load=0xd6d6d6d6`,
`get=0x56`, `set=0xffff`, and what must happen before 1380 MHz is testable.

## Artifact and tooling

| Item | Value |
|---|---|
| Object | `nv-kernel.o_binary` from `NVIDIA-Linux-x86_64-580.178.04.run` (`kernel/nvidia/`) |
| SHA-256 | `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b` |
| Provenance | Matches `original_artifact_sha256` in `reports/gv100-pmu-init-validation.json` |
| Ghidra | 12.2 (`/opt/ghidra`), headless project `analysis/ghidra-gv100/gv100-580` |
| Envytools | `nvbios`, `nvagetbios` etc. installed from AUR (`envytools-git`) |
| Outputs | `analysis/ghidra-gv100/volt-dump.txt`, `volt-framework.txt`, `volt-pbit.txt` |

Ghidra displays every function `0x3207f0` below the ELF `nm` address (the loader
rebased the object). Example: `_nv060702rm` is `0x9d7220` in `nm` and
`0x06b46a30` in Ghidra. The addresses in `pmu_volt.rs` are the Ghidra ones.

## The RPC is not the bug

`_nv060702rm` (Ghidra `0x6b46a30`, `nm 0x9d7220`, size `0xd3`) builds exactly
the message the Rust code builds:

```
mov $0xe00,%eax ; mov %ax,0(%rbp)   ; unit 0x0e, byte 0 = 0
movb $0x3,0x2(%rbp)                 ; function 3 (VOLT_LOAD)
mov $0x10,%ecx                      ; 0x10-byte message
call _nv052461rm
```

`_nv060700rm` (Ghidra `0x6b464a0`, `nm 0x9d6c90`, size `0x2f5`) is the group
poster: it checks the three command-set objects at `+0x180`, `+0x158+0x20` and
`+0x420`, then calls `_nv053004rm` (the INIT client-loop poster). The three
groups are the same classes and 0x14-byte LPQ messages the driver already uses.

## Why `0xd6d6d6d6` is not a PMU status

`runtime_pmu_volt_init_and_scale` packs each call as:

```rust
Ok(st)  => st.0 & 0x7f,
Err(st) => 0x80 | (st.0 & 0x7f),
```

so `0xd6` is `0x80 | 0x56` — an `Err(NvStatus(0x56))`, not a PMU reply of
`NV_ERR_NOT_SUPPORTED`. A PMU reply of `0x56` would be returned as `Ok(0x56)`
and print `0x56`; the 0x80 bit would never be set.

Worse, `execute_with_scratch` sets `self.failed = true` when the PMU returns a
non-OK reply. The next call would then return `Err(INVALID_STATE)` and print
`0xc0`, not `0xd6`. A uniform `0xd6d6d6d6` across all four calls is therefore
only possible if each call failed **before posting**, at one of these paths:

```rust
if self.failed { return Err(INVALID_STATE); }        // would be 0xc0
let memory = self.memory.as_mut().ok_or(NOT_SUPPORTED)?;   // 0xd6
let heap_offset = match memory.allocate(heap_bytes as u16) {
    Allocation::Allocated { offset } => ...,
    _ => return Err(NOT_SUPPORTED),                  // 0xd6 (Pending or Rejected)
};
```

`Allocation::Pending` is the original's "0x51, poll again" result
(`_nv055426rm`); `pmu_command_memory.rs` models it, but `execute_with_scratch`
collapses it to NOT_SUPPORTED and gives up. The request sizes are:

| RPC | request | scratch | heap bytes | 32-B blocks |
|---|---:|---:|---:|---:|
| VOLT_DEVICE group | 0x14 | 0x40 | 0x68 | 4 |
| VOLT_RAIL group | 0x14 | 0x50 | 0x78 | 4 |
| VOLT_POLICY group | 0x14 | 0x20 | 0x48 | 3 |
| VOLT_LOAD | 0x10 | 0 | 0x24 | 2 |

So the first three calls needed a 3–4-block contiguous run and did not get one.
The PMU never saw a single VOLT message. The 768750 retry would have failed in
the same place, before the voltage matters.

Two remaining possibilities, distinguishable only by measurement:

1. `self.memory` is `None`: `CommandMemory::new` rejected the INIT region
   (more than `BLOCK_COUNT = 128` 32-byte blocks, i.e. > 4 KiB).
2. The pool is present but fragmented/exhausted; `largest_run < 4` blocks.

## The constructors are also incomplete (second-order, but real)

`_nv060941rm` (VOLT_DEVICE, `0x6b3fb50` Ghidra, size `0x3de`) and
`_nv060968rm` (VOLT_RAIL, `0x6b3a6b0`, size `0x2e5`), `_nv060945rm`
(VOLT_POLICY, `0x6b43c20`, size `0x3b4`) do not just write one header and one
entry:

| Group | region 1 | region 2 |
|---|---|---|
| DEVICE | `0x10` hdr + `0x40` entries, `0x810` | — |
| RAIL | `0x20` hdr + `0x50` entries, `0xa20` | `0x10` hdr + `0x60` entries, `0xc10` |
| POLICY | `0x10` hdr + `0x20` entries, `0x410` | `0x10` hdr + `0x60` entries, `0xc10` |

The driver writes only the primary surface at `0x1e4b50` / `0x1e5770` /
`0x1e5360`; the second `0xc10` surface is never written. The constructors also
run in an **Init stage**, not a Load stage: the original's INIT client loop
contains the three 0x14-byte group posts at positions 17–19 (notes 8.4), and
`PmuTaskStack` only marks VFE. `Transport::receive_init` calls
`io.init_done()`, which is `Ok(())` in `pmu_bringup.rs` — a no-op. The
original's `init_done` is `_nv053004rm(…, 0x2d)` plus the client notifications.

The entries themselves come from the VBIOS `BIT 'P'` tables, not constants:

- `_nv060673rm` / `_nv016574rm` fill the device entry from object fields
  `+0x872..+0x91c` (PWM type, base/scale, min/max, step, source, GPIO, period).
- `_nv060766rm` / `_nv060764rm` fill the rail entry from `+0x20..+0x34`,
  `+0x84..+0x89`, `+0x108/+0x10a` and the equation indices at `+0x1c/+0x20/+0x24`,
  `+0x38/+0x3c`.
- `_nv000275rm` (`0x103e` bytes) and `_nv000276rm` (`0x993`) parse the P-bit
  table into those fields; `_nv060101rm` gets the ROM pointer from `+0x444` and
  size from `+0x124c/+0x1250`.

`write_volt_device_pwm_entry` and `write_volt_rail_logic_entry` currently
synthesize `300 mV`, `1 V`, `0xffff` equation indices and a single boot-voltage
rail. That is not the board's V/F table. Even after the allocator is fixed, the
PMU is likely to reject these entries or load a curve that cannot reach 1380.

## Correct order of work

1. **Diagnose the pool, not the voltage.** Add a log of
   `transport.memory` state (`Option`, `block_count`, `largest_free_bytes`)
   and the `Allocation` result before the VOLT calls. This is a measurement
   change only; it does not touch the RPCs or the rail.
2. **Handle `Allocation::Pending` as the original does** (poll until a block
   frees or the timeout expires) instead of returning NOT_SUPPORTED. If the
   pool is merely fragmented, this lets the group commands reach the PMU.
3. **Move the VOLT group construction/posting into `init_done`** (or the INIT
   client loop), not the P0-boost path. The heap is fresh there, and the unit
   is initialized there in the original. This is the structural fix.
4. **Feed the entries from the VBIOS P-bit table** (or replay the stock
   driver's captured group bytes). The second `0xc10` surface must be included.
5. Only after those: retry `v100_p0_volt_uv=768750` and read the actual PMU
   reply. Until the messages reach the PMU, the corrected target is unobservable.

## What is still unknown

- The PMU INIT `+0x20/+0x22` command-memory offset and size on this board
  (needed to know whether the pool is None or just fragmented).
- The class/offset of the second `0xc10` surface.
- Whether VOLT can be loaded with only the three group posts, or whether the
  full INIT client set (Perf/Pmgr/Therm/ClockManager) must run first.
- The P-bit entry format for this exact VBIOS; the format strings (`2b1w5d`,
  `2b1w6d2w`, …) are in the object but the ROM itself has not been dumped.

## Evidence labels

- `[D]` decompiled 580.178.04 `nv-kernel.o_binary` (this dossier).
- `[T]` original INIT trace positions 17–19 and 0x14 sizes (notes 8.4).
- `[A]` repo's existing REA notes and `pmu_volt.rs` constants.
- `[E]` the 2026-12-02 12:06:59 log line (`load=0xd6d6d6d6 get=0x56 set=0xffff`).

## Measurement prepared (2026-12-02)

Commit `a570589` adds the pool diagnostic. `Transport::command_memory_state()`
reports `(block_count, largest_free_bytes)` and `runtime_pmu_volt_init_and_scale`
logs it once as `GV100 PMU CMDMEM present=… blocks=… largest_free=…` before the
first VOLT group. Module sha256
`d437a59aa035ccc47255276222780ce624622cdce9aaec3de5f5eb1eb2e80cab`;
full gate 986/0, 31 PASS + 2 SKIP. Nothing was loaded; OSS120 stayed live.

The next window reads that line before touching the voltage:

| Log | Meaning | Next |
|---|---|---|
| `present=0` | `CommandMemory::new` rejected the INIT region (>128 blocks) | raise/parameterise the pool cap from INIT +0x22 |
| `present=1`, `largest_free < 96` | pool is full/fragmented; no 3-4 block run | handle `Allocation::Pending` (poll) and/or move the groups to INIT |
| `present=1`, `largest_free >= 96` | allocation should succeed | the failure is elsewhere; capture the post attempt |

Do not retry `v100_p0_volt_uv=768750` before this line is read: the messages
still never reach the PMU, so the target cannot be observed.

## Fix applied (2026-12-02, `c6a1217`)

The VOLT upload now runs immediately after `wait_init()`, before SEC2 and the
NVDEC/NVENC boots, so the 3–4 block allocation sees the pool before the later
commands consume it. The late GET/SET path is unchanged, and `execute_with_scratch`
now reports `Allocation::Pending` as `0x51` and `Rejected` as its own status
instead of flattening both to NOT_SUPPORTED.

It is not inside `init_done` because `receive_init` already holds `&mut Transport`;
`PmuIo` reaches the same transport through `Parts`, so calling `execute` there
would alias it. The original's `init_done` uses `_nv053004rm`, a non-waiting
batch poster; the Rust transport has one synchronous `pending` slot and no
batch-post API. Sending immediately after INIT is the closest safe point.

Module `c1e85295f84f86b8b9cee8c90939f111caf16527b208aead5ce951d5dec99a44`;
full gate 986/0, 31 PASS + 2 SKIP (native_compute, gsp_620_headers). Nothing
was loaded; OSS120 stayed live.

Next window, in order:

1. `GV100 PMU CMDMEM present=… blocks=… largest_free=…`
   - `present=0` → the INIT pool is absent; fix `CommandMemory::new`/`+0x22`.
   - `present=1`, `largest_free < 96` → still no 4-block run; the pool is
     already fragmented at INIT (investigate the earlier command owners).
   - `present=1`, `largest_free >= 96` → the groups now reach the PMU.
2. `GV100 PMU VOLT … load=… get=… set=…`
   - `load=0x0` → the groups loaded; the GET/SET result decides the rail.
   - `load=0x56` (a real `Ok(0x56)`, no high bit) → the unit rejects the
     synthetic entries or needs the INIT-stage batch; the next work is the
     VBIOS P-bit entries and the second `0xc10` surface.
   - `load=0xd1` → `Allocation::Pending` even at INIT; the pool is fragmented
     before the upload and the earlier command owners must be audited.
   - `load=0xda` → the pool region is too small; `+0x22`/`BLOCK_COUNT`.

## Window result (2026-12-02 18:46, GPU1, `v100_p0_volt_uv=768750`)

First open was triggered with raw `cat /dev/nvidia-rs-rmapi-gpu0` (the wrong
trigger). The new diagnostic printed:

```
GV100 PMU CMDMEM gpu=0x00000300 present=1 blocks=64 largest_free=2048
GV100 PMU VOLT  gpu=0x00000300 load=0xd6d6d6d6 get=0x56 set=0xffff \
                uv=718750->800000 period=160 vid0_pwm1=0x00000043->0x00000043
```

Two facts:

1. The pool is **present, 2 KiB (64 blocks), fully free** at the early point.
   Allocation was not the failure this time. `0xd6d6d6d6` is still
   `Err(0x56)` from a later `execute_with_scratch` step (surface write, bus
   flush, head write, or reply matching). A per-step log is required.
2. The target was `800000`, not `768750`: the C module parameter still clamped
   at the old 800 mV floor. Fixed in `nv_rs_v100_p0_volt_uv` (source), module
   rebuilt as `066ad397…`; no hardware run since.

The first-open teardown then logged `bringup note 414300ff dead0007`
(`REGIONS_STILL_SET`). `rmmod` succeeded, but rebinding stock `nvidia` oopsed
in `_nv028263rm`/`rm_init_adapter` (CR2=0), `nvidia-smi` stuck in D state, a
warm reboot hung, and only a cold power off restored the stock driver. This is
now a hard rule in `AGENTS.md` and `VOYAGER.md`: on `414300ff dead0007`, do not
rebind and do not reboot; cold power off.

The early VOLT placement (before SEC2) is also a candidate for the ACR alarm.
The next run should place the upload after `fecs_discover`/SEC2, use the
namespace launcher, and collect the step log before any stock rebind.

## Fixes applied after the 2026-12-02 window (`25ac4c6`)

- `execute_with_scratch` now calls `Io::command_step(unit, function, step,
  status)` on every publication failure; `PmuIo` logs it as
  `PMU CMDSTEP … step=… status=…` only while `v100_p0_volt_uv` is set. Steps:
  1 request flags, 2 timeout start, 3 missing pool, 4 pending, 5 rejected,
  6 offset, 7-9 queue head reads, 10 index, 11 header, 12 surface write,
  13 bus flush, 14 head write, 15 wait error, 16 non-OK reply, 17 firmware
  0x2a.
- The VOLT upload moved from immediately after `wait_init` to after
  `fecs_discover`, before the NVDEC/NVENC boots. The pre-SEC2 placement is the
  candidate for `414300ff dead0007`.
- Module `4b89c91dcc8f23ff3feae14ca9d861ba9424ec08587e706dfa05d39951b750f4`;
  full gate 986/0, 31 PASS + 2 SKIP.

The next window reads `CMDMEM`, then `CMDSTEP`, then `VOLT`. Do not rebind
stock on `414300ff dead0007`; cold power off.

## Upstream findings and RXFAIL instrumentation (`76187cf`)

The same `load=0xd6d6d6d6 get=0x56 set=0xffff` signature is now reported on
two independent V100 boards in `QuixiAI/nvdriver` issue #136: a
V100-SXM2-16GB on a third-party SXM2-to-PCIe adapter (VBIOS 88.00.4F.00.09)
and a V100-SXM2-32GB on a Supermicro SYS-6028R-T. It is not Voyager-specific.

The thread's conclusion "0x56 comes back for all four RPCs, so it is the
unit" is not supported by this code. `0xd6` is `0x80|0x56` from `Err`, and a
real PMU `0x56` reply would set `failed` and make the next calls `0xc0`.
`get_st`/`set_st` also used `Err(st) => st.0`, so `get=0x56` conflated
`Ok(0x56)` with `Err(0x56)`. The uniform `d6d6d6d6` is a reply-path or
publication failure, not four PMU rejections.

New instrumentation:

- `Io::receive_fail(reason, message, want_sequence, head, tail)` with
  `RX_UNIT_ZERO` (1), `RX_ZERO_LENGTH` (2), `RX_LENGTH_MISMATCH` (3),
  `RX_SEQUENCE` (4), `RX_NO_PENDING` (5), `RX_PENDING_DONE` (6).
- `PmuIo` logs `PMU RXFAIL gpu=... reason=... unit=... seq=... want=...
  head=... tail=... size=... len=...` only while `v100_p0_volt_uv` is set.
- `get_st` and `set_st` now pack `Err` with `0x80`, so the VOLT line
  distinguishes `Ok(0x56)` from `Err(0x56)`.

Upstream is 107 commits ahead (`9c5d74c`, 2026-12-02) and has no VOLT fix.
It still has `MIN_SAFE_VOLT_UV = 800_000` and `BOOT_VOLT_UV = 830_000`; our
`718_750` decode remains the correct one. `ffb92af` (ECC SEC/DED swap) is not
in our base. PR #203 fixes the `0x2080e61e` gate, but its sensorless
open-loop governor steps to 862 MHz and costs ~25%; do not enable it here.

Next window: read `CMDMEM`, then `CMDSTEP`, then `VOLT`/`RXFAIL`. Step 15
plus an `RXFAIL` reason names the reply bug; step 12/13/14 names
publication; step 16 with a real `0x56` is the only case that justifies the
VOLT device object / VFE→THERM task-stack work.

## OEM INIT-loop evidence the field report missed (2026-12-02, Ghidra)

Fresh decompilation of `_nv060700rm`, `_nv060808rm`, `_nv060807rm`,
`_nv051824rm`, `_nv051847rm` (Ghidra project `gv100-580`; dumps
`/home/master/analysis/ghidra-gv100/client-dump.txt` and
`client2-dump.txt`):

- `_nv060700rm` is the VOLT client's post-init callback, not a load. It
  returns 0 immediately when `obj+0x152 == 0`. Only when that byte is set
  does it check `+0x180`, `+0x158` and `+0x420`, then call `_nv053004rm` to
  post the three `BOARDOBJ_GRP_CMD` groups.
- `_nv060808rm` sets `+0x152 = 1` only after **five** constructors succeed:
  `_nv060704rm` -> `_nv060971rm` -> `_nv060941rm` -> `_nv060945rm` ->
  `_nv060977rm`. The fifth reads `rm+0x2120` and its `+0x9ed`/`+0x9ee`
  flags, then binds `rm+0x1e08` through `_nv060874rm` into `+0x6a8`.
- `_nv060807rm` treats a `0x56` from `_nv060808rm` as a **non-fatal
  fallback**: it continues through `_nv060129rm`, `_nv049786rm`,
  `_nv060929rm`, `_nv060938rm`, `_nv060927rm` and the `_nv060800rm` path
  instead of aborting. In that case `+0x152` stays 0 and the groups are
  never sent.
- `_nv051824rm` is the INIT client loop: `_nv053004rm(...)` then walks the
  list at `PMU+0x18d8` (`+0x88` link) calling every client's vtable +68.
  `_nv051847rm` runs it inside the INIT interrupt pass and only sets the
  state word to 4 after it returns 0.
- Therefore the three VOLT groups are **commands 17-19 of the INIT client
  loop** (Perf 1-4, Pmgr 6-9, VOLT 17-19, Therm 24-27, Clock 30-34), not a
  standalone post-FECS upload. The field report's
  `VFE -> THERM -> VOLT -> CLK -> PMGR -> PERF` order is not the OEM's
  loop order.
- The device-object flags gate each operation: `+0x9b6` (SET), `+0x9b7`
  (GET/GRP), `+0x9d1` (POLICY), `+0x9dd` (RAIL/GET), `+0x9ed`/`+0x9ee`
  (fifth constructor), `+0x152` (overall supported). Our driver has none of
  them; it writes synthetic surfaces and posts the groups directly.

Implication: the upstream "send `VFE_LOAD`/`THERM_LOAD` then VOLT" experiment
does not reproduce the OEM sequence. The OEM either posts the three groups as
client callbacks after the Perf/Pmgr groups, or, when `+0x152 == 0`, skips
them entirely. `0x56` from `_nv060808rm` is a fallback signal in the OEM, not
the PMU's answer to a standalone VOLT RPC. The next implementation step is to
reproduce the OEM's client-object construction and INIT-loop placement (or at
least the Perf/Pmgr groups before VOLT), not to invent a new VFE/THERM payload.

### Public cross-check (2026-12-02)

The INIT-loop placement is not a new hypothesis: the upstream repository's own
`analysis/closed-driver-580/pmu-implementation-notes.md` already says it. The
fetched `master` copy is byte-identical to ours
(sha256 `96916c59ea1c4366f1d952281c4c4e6f08ce3f9f1130a454f65e80840e7c82fa`):

- line 225: commands 17-19, LPQ, `0x14` each, surfaces `0x1e4b50`, `0x1e5770`,
  `0x1e5360`, engine `OBJVOLT (_nv060808rm)`.
- lines 241-245: "Commands 1-38 run inside the INIT interrupt pass ... they come
  from the client loop of the INIT handler (`_nv051847rm` -> `_nv051824rm`:
  `_nv053004rm(..., 0x2d)`, then vtable +68 of every object on the list at Pmu
  base +18d8 ...). Every group was constructed in an Init stage; none of the
  group constructors is reached from a Load."

Raw URL:
`https://raw.githubusercontent.com/QuixiAI/nvdriver/master/analysis/closed-driver-580/pmu-implementation-notes.md`

The open-source 580.178.04 tree explains why there is no public implementation
to compare against, and confirms the RM object exists:

- `src/nvidia/inc/kernel/gpu/gpu_child_list.h:187` declares
  `OBJVOLT` as a GPU child (`GPU_GET_VOLT`, `pVolt`).
- `src/nvidia/generated/rmconfig.h:648-649,718,735` sets
  `RMCFG_MODULE_PMUCLIENT 0`, `RMCFG_MODULE_PMU_CLIENT_IMPLEMENTER 0`,
  `RMCFG_MODULE_VOLT 0`, `RMCFG_MODULE_PMU 0` for the open/GSP profile.
- `src/nvidia/src/kernel/gpu/pmu/kern_pmu.c` is only the GSP `KernelPmu`
  wrapper; there is no proprietary `pmu_init.c` or `volt.c` in the drop.
- `src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080volt.h` is a 38-line stub
  (includes only), so the internal `VOLT_POLICY_CLIENT_PERF_CORE_VF_SEQ` and the
  class IDs are not public.

So the five-constructor chain and the `+0x152` gate are new Ghidra evidence,
not something the open source could have supplied. The upstream notes stop at
"the group was constructed in an Init stage"; they do not name `_nv060700rm`
(the poster), `_nv060977rm` (the fifth constructor), or the `0x56` fallback in
`_nv060807rm`.

Public descriptions of the V/F path agree with the INIT-time, VBIOS-derived
model: the driver reads the VBIOS configuration and forwards it to the PMU
performance task during GPU initialization, and the V/F curve is Speedo/CVB
based (igorslab, "NVIDIA GPU Telemetry: Speedo and Continuous Virtual Binning").
That argues against synthetic surface entries.

The envytools PMU microcode command table lists firmware error codes
`0x00..0x07` only; `0x56` is not one of them. It is the RM
`NV_ERR_NOT_SUPPORTED` status, consistent with `_nv060807rm` using `0x56` as a
non-fatal fallback from `_nv060808rm`, not as a PMU microcode error.

Refined conclusion: the field report's `VFE -> THERM -> VOLT -> CLK -> PMGR ->
PERF` experiment is not the OEM sequence, and the evidence was already in the
upstream repo's own notes. The missing execution detail is the client callback
`_nv060700rm` and its `+0x152` gate. Measure CMDSTEP/RXFAIL first; if the PMU is
rejecting, reproduce the INIT client-object path (at minimum Perf/Pmgr before
VOLT), not bare `VFE_LOAD`/`THERM_LOAD`.

## Window 2026-12-02 20:04: the `0x56` is the PMU halt, not VOLT

The RXFAIL build (`01d350c1...`) reached the VOLT path on GPU1 at
`bringup=9` with `v100_p0_volt_uv=768750`:

```
GV100 PMU CMDMEM gpu=0x00000300 present=1 blocks=64 largest_free=2048
bringup note 504d0063 00000200   <- NOTE_DUMP: halt marker
bringup note 504d0064 00000011   <- EXCI = 0x11
bringup note 504d0065 00000000   <- DBG = 0
bringup note 504d0066 00000560   <- PMU PC = 0x560
PMU CMDSTEP unit=0xe func=0x0 step=15 status=0x56
... (the same block before all three group commands)
PMU CMDSTEP unit=0xe func=0x3 step=15 status=0x56
PMU CMDSTEP unit=0xe func=0x4 step=15 status=0x56
GV100 PMU VOLT ... load=0xd6d6d6d6 get=0xd6 set=0xffff uv=718750->768750
```

- **No `PMU RXFAIL` line.** `Transport::receive` never refused a reply. The
  `0x56` is `PmuIo::halted()` returning `SERVICE_HALT`; `wait_reply` propagates
  it as step 15, and `runtime_pmu_volt_init_and_scale` packs the `Err` as
  `0xd6`.
- The halt is at PC `0x560`, EXCI `0x11`. It appears before the **first**
  VOLT group command (`func=0`), so the PMU never evaluates the VOLT payload.
  This is consistent with the OBJVOLT object/INIT-loop prerequisite: the group
  is posted in a state the PMU does not accept.
- The OEM halt handler `_nv052476rm` (Ghidra `0x6b8a1a0`) handles this path:
  it reads `PMU+0xb08`, sets the halted flag, calls `_nv052233rm(0,0)` /
  `_nv028526rm()`, and writes `0x10a100` (`_nv053912rm(0x10a100, 0, 2, 0)`)
  before returning 1. Our `halted()` only dumps EXCI/DBG/PC and returns
  `SERVICE_HALT`; it never clears the halt.

Recovery: the teardown logged no `414300ff dead0007` (ACR regions clean).
`nvidia_rs` was unloaded and GPU1 rebound to stock, but `rm_init_adapter`
failed `0x23:0xffff:1587` and `nvidia-smi` saw only GPU0. A cold power off
(rocker) restored both V100s: ECC 0/0, 877 MHz, stock 580.178.04.

Next code step, in order:

1. Reproduce `_nv052476rm`: clear the halt (`0x10a100` path) and return a
   handled/typed halt status instead of flattening to `SERVICE_HALT`.
2. Do not post the VOLT groups until the OBJVOLT object/INIT client-loop state
   exists (`+0x152`), or reproduce the Perf/Pmgr groups before them.
3. Re-run the same window; a real VOLT status or a clean load is then
   observable. The RXFAIL path remains for the reply-matching branch, but it
   is not this failure.

Full evidence: `/home/master/.cache/driver-qa/window-20261202-halt.log`,
`/home/master/.cache/driver-qa/dmesg-20261202-pmu-halt.log`,
`/home/master/analysis/ghidra-gv100/halt-dump.txt`.

Upstream ticket opened: `QuixiAI/nvdriver#353` (GV100 PMU halt, Xid 62,
EXCI 0x11, PC 0x560; `0xd6d6d6d6` is the halt path). The PR #227
`pmu_volt.rs` VBIOS `P[20]` scan fix is ported in `79d2930` and the module
is rebuilt as `3ced3e0a...`; full gate 988/0, 31 PASS + 2 SKIP. This scan
fix is correct but is not the halt cause; the halt still needs the OEM
`_nv052476rm` clear and the command-element scratch/gate work.

Scratch copy implemented in `16647a3`: `execute_with_scratch_data` writes the
request into the firmware command memory and copies the VOLT group entry into
both the heap and the 0x800-byte command element. Regression test uses
disjoint command memory (0x4000) and LPQ (0x8200) regions. Module
`07f311d8...`; full gate 989/0, 31 PASS + 2 SKIP. Remaining before the next
window: `_nv052476rm` halt clear and the OBJVOLT/INIT-loop gate.

Fail-fast added in `e13927e`: a wait error now sets `Transport::failed`, so a
PMU halt aborts the sequence instead of posting the remaining VOLT groups into
a halted PMU. Module `29bb7a81...`; full gate 989/0, 31 PASS + 2 SKIP.

Public stability cross-check before the next window: `LIST_POISON` fix
`9021e9d` is in HEAD; issue #117's V100-PCIE-32GB field report has 100%
deterministic 31B `llama-server` parity and ~99% stock decode with zero
Xid/oops at stock clocks. The public "beating OEM" claims (Phoronix,
igorslab, wccftech) are clock-driven (HBM 1107 / GPC 1290), not a different
driver efficiency; the 1380/1530 VOLT path is still ours to prove.

## Window 2026-12-02 21:05: scratch copy did not prevent the halt

Module `29bb7a81...` (request into command memory + group entry into both the
heap and the 0x800-byte element, plus the failed-wait fail-fast) still halted
the PMU on the first VOLT group:

```
504d0063 00000200   # halt marker
504d0064 00000011   # EXCI = 0x11
504d0065 00000000   # DBG = 0
504d0066 00000560   # PMU PC = 0x560
PMU CMDSTEP unit=0xe func=0x0 step=15 status=0x56
GV100 PMU VOLT ... load=0xc0c0c0d6 get=0xc0 set=0xffff
```

The fail-fast worked: one CMDSTEP, then `0xc0` for the remaining calls. The
scratch copy was necessary but not sufficient; the group command is invalid
until the OBJVOLT object/INIT client-loop state exists (`+0x152`).

Teardown then logged `414300ff dead0007`. That is a **consequence**, not a
separate ACR bug: the ACR unload image runs on the PMU (`PMU+2e0
_nv052043rm`, `acr-load-implementation-notes.md`), so a halted PMU cannot
clear the WPR regions. The local notes already warned that a failed ACR
unload leaves the regions locked and that the original's cleanup crashed on
this machine (2026-11-19). Public Xid 62 reports (RTX 2080 Ti, RTX 4070,
RTX 5070, RTX PRO 6000) all say a full PSU power cycle is the only reliable
recovery; a warm reset/FLR often fails.

Recovery used: unbind GPU1 from `nvidia_rs`, `rmmod`, then **rocker cold
power off**, wait, power on. Both V100s returned on stock 580.178.04 with
ECC 0/0 and 877 MHz.

Next: do not post the VOLT groups until the OBJVOLT client object and the
INIT loop have run. Until that is implemented, `v100_p0_volt_uv=0` keeps the
driver on the stable 1290 path. Issue: `QuixiAI/nvdriver#353`, comment
`7358815069`.

Fail-closed guard `e1591e2`: `volt_groups` defaults to 0. A
`v100_p0_volt_uv` override now logs

```
GV100 PMU VOLT skipped ...: OBJVOLT/INIT client-loop state not implemented;
keeping the boot rail and the 1290 MHz cap
```

and returns without posting any VOLT group, so the PMU cannot halt and the
ACR unload cannot leave `414300ff dead0007`. The experimental upload remains
behind `volt_groups=1` for the day the OBJVOLT object/INIT client loop is
ported. Module `7cb49d9f...`; full gate 989/0, 31 PASS + 2 SKIP.

## Guard window 2026-12-02 21:28: VOLT skipped, no halt

Module `7cb49d9f...` with `v100_p0_volt_uv=768750` and `volt_groups` at its
default 0:

```
nvidia_rs: GV100 PMU VOLT skipped gpu=0x00000300 target=768750 uV:
           OBJVOLT/INIT client-loop state not implemented;
           keeping the boot rail and the 1290 MHz cap
```

- No `CMDSTEP` line, no `NOTE_DUMP`/halt block, no `414300ff dead0007`.
- First open succeeded; `nvidia-smi` showed the card at 35 C, 0 MiB, 250 W.
- Unbind + `rmmod` + stock restore passed; both V100-PCIE-32GB back on
  `580.178.04`, 0 MiB, ECC 0/0, 877 MHz; `nvidia-persistenced` and `netdata`
  restarted.
- OSS120 reload started afterwards.

The fail-closed guard closes the crash/power-cycle path. The experimental
upload remains `volt_groups=1`; the next real unlock is the OBJVOLT/INIT
client-loop port.

## Early-timing opt-in (`37f7aef`)

`volt_early=1` (requires `volt_groups=1`) posts the three VOLT groups
immediately after PMU INIT, before SEC2/FECS, matching the OEM INIT-client
placement. Default 0 keeps the post-FECS path; the fail-closed guard
(`volt_groups=0`) remains the default. Module
`4b89c91dcc8f23ff3feae14ca9d861ba9424ec08587e706dfa05d39951b750f4`; full
gate 989/0, 31 PASS + 2 SKIP.

Next window: `volt_groups=1 volt_early=1 v100_p0_volt_uv=768750`. If the PMU
still halts at PC 0x560/EXCI 0x11, the timing alone is not enough and the full
OBJVOLT/INIT client-loop port is required. If it does not halt, read the VOLT
status and the VID0 PWM duty before restoring stock.

## Early+scratch window 2026-12-02 21:37: failed before the VOLT path was proven

Module `2c476088...`, `volt_groups=1 volt_early=1 v100_p0_gpc_ndiv=184
v100_p0_volt_uv=768750`. The first open returned no device
(`nvidia-smi`: `No devices were found`) and the teardown logged
`414300ff dead0007`.

The dmesg ring retained only the alarm, not the `VOLT`/`CMDSTEP` lines, so
the failure point is **unproven**: the first open may have failed before the
early VOLT block, or the early group may have halted the PMU. A cold power
off restored both V100s.

Consequences:

- Early timing + scratch is **not validated**. Do not claim it works.
- The early shortcut is not the path; the full OBJVOLT/INIT client-loop port
  (five constructors, `+0x152`, Perf/Pmgr before VOLT, `_nv060700rm` inside
  `_nv051824rm`) remains the only known route to 1380.
- If the early path is revisited, capture `dmesg -w` from before the first
  open and increase the ring buffer, so the failure point is readable.
- Default remains `volt_groups=0`: a plain VOLT override is skipped and the
  driver stays on the stable 1290 path.

Evidence: `/home/master/.cache/driver-qa/window-20261202-early-volt-full.log`.
