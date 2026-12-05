# Overnight REA report — 2026-12-03/04

Branch `voyager/safe`, start `888acdfc`, no hardware touched.

## GitHub

Cool3reeze replied at 20:11Z (issue #136, comment `7390853459`):

- `VOLT_SET_VOLTAGE` **is** sent by stock: unit `0x0e` func `0x02`, three
  times, first at **#259**, `+0x10=1`, `+0x14=1`, `+0x1c=737500` uV;
  preceded by #257 (func 5) and #258 (unit `0x0d` func `0x0b`).
- Commands 17-38: VOLT groups/LOAD/GET; THERM (unit `0x14`) funcs 6/3,
  classes `0x25,0x22,0x23,0x24`, funcs `0x0a`/4; CLK (unit `0x0d`)
  classes 1-6, funcs `0x0a` x2; PERF func 2.
- Copy-out reference span: nine non-zero bytes, count 8, `01 ff ff` +
  count 7 at `0xc10`; only one type-2 device, none for our four.

We posted a correction (`7391823144`) with the section-relative reloc
evidence and three asks: #259-261 `+0x1c` values, #257/#258 fields, and
the unit `0x0e/0x0d/0x14` commands between #39 and #259. A follow-up
(`7394694772`) asks for the #23/#258 unit bytes.

The repository moved: `QuixiAI/nvdriver` -> **`nvdriver/nvdriver`**
(GitHub API ID `1474889702`); the issue #136 URL redirects. The morning
update is posted as
[`#issuecomment-7402011984`](https://github.com/nvdriver/nvdriver/issues/136#issuecomment-7402011984).

## Corrections

- **SET is reachable**, not dead code. `_nv050320rm` stores
  `_nv014814rm` at `obj+0x460` via `R_X86_64_32S .text+0x8ac780`
  (file offset `0x8ac84f`); the chain runs `_nv050311rm` case 9 ->
  `_nv060974rm`. The old scan only counted symbol-named relocations.
- The **0xC0 caller struct**: `rpc+0x10` client, `rpc+0x14` input[0],
  `rpc+0x18..0xd8` verbatim struct; the uV is its second dword at
  `+0x1c`. The old builder wrote a second copy at `+0x20`; removed.
- The **func-5 sanity** builder is the SET sibling: same frame, length
  `0xd8`, func 5. Added `init_volt_sanity_rpc`.
- **Node callbacks are real**: the `mov $0,%rsi` is an unrelocated
  immediate; a section-relative `.text` addend supplies the callback.
  All 54 `_nv052999rm` sites mapped in `init-node-map.txt`. The VOLT
  node (`_nv060690rm`) uses `_nv016598rm`, which has a groups+LOAD
  branch and a sub-object init branch (`_nv060701rm`).

## Code

- `pmu_volt`: SET struct corrected; func-5 sanity builder; byte-exact
  tests (`53534a1f`).
- `pmu_bringup`: new `volt_set_late` and `volt_sanity` params (default
  0). Late mode keeps groups/LOAD/GET in `init_done` and runs the
  stepped SET after SEC2/FECS, matching stock's #259 timing (`f876134a`).
- `pmu_init_groups`: Perf classes corrected to the recorded stream
  `0x1c,0x1b,0x19,0x1a`, cross-checked against
  `gv100_pmu_tables::GROUPS` (`bcf9226f`).
- `pmu_therm_clk`: THERM unit `0x14` funcs 6/0xa/4/0xb/2/5 and CLK unit
  `0x0d` func 0xa, with byte-exact tests. The two CLK domain bytes 5/6
  match the trace's #35/#36 (`8d67bf40`).
- `pmu_volt`: the ramp uses the stock **18,750 uV** step (3 x 6,250),
  so 718,750 -> 737,500 -> 756,250 -> 768,750 is three SETs, exactly
  #259-#261; the func-5 sanity carries the first step (`56ebb562`,
  `f941aa61`).
- `gv100_pmu_tables`: class map for all 105 registrations
  (`04afcb2f`, `group-class-map.txt`); unit `0x14` = THERM classes
  `0x22..0x25`, unit `0x0d` = CLK classes 1-6.

## PMU ucode (local R&D)

The LS image and a 5.1 MiB disassembly are in
`/home/master/.cache/driver-qa/pmu/` (`gv100_pmu_ls.bin`, `pmu_ls.clean`,
`volt-region.txt`). New findings:

- The window15 copy-out halt `0x1bad` maps to byte `0x1bad0` (16-byte
  PC units): `ld b32 $r9 D[0x10e4]`, a list walk with `r14 = 0xc1dc` as
  the bad DMEM pointer. The `0x65` is a ucode shape/state failure, not
  the transport. See `pmu-ucode-copyout.md`.
- The `0x25d80` byte==2 check is on the internal request object, not the
  surface entry; the stock surface entry byte 0 is 3, so the device
  writer is correct. Do not change it to 2.
- The same region confirms the `0x1e4b50` / `0x1e5770` super-surface
  offsets.

## Gate

`tools/validate_all.sh --offline` with the project toolchain at the
final HEAD `70654b6d`: all PASS, **1334 tests, 0 failed**, 3 expected
SKIPs. Module
`c9c4b584e1bca7adf60746ef90565b82db841f17707c5dc6e85da34800b08619`.

Final backup `/v/backups/voyager-stack-20261204-0515` verified: 26
files, **1,668,358,584 bytes, 0 SHA256 mismatches**; manifest HEAD
`70654b6d`, module `c9c4b584…` inside the worktree. The earlier
snapshots `20261203-2109` and `20261204-0506` were also verified (0
mismatches).

## Post-window addendum (05:55 UTC)

The THERM class-0x25 group is now decoded to byte-level entry geometry
(see `analysis/closed-driver-580/therm-clock-init.md`): the primary
`0x3c8c0` group is a `0x20`-byte header plus `0x20` entries of `0x10`
bytes (`0x220`), and the copy-out `0x41d20` is a `0x10`-byte header
plus `0x20` entries of `0x20` bytes (`0x410`). `obj+0x7730` (VBIOS
table `0x12`) fills `entry[8]`; `obj+0x7734` bit 0 is the constructed
flag. This removes the "entry layout unknown" blocker for the first
THERM class. Posted as
[`#issuecomment-7402907301`](https://github.com/nvdriver/nvdriver/issues/136#issuecomment-7402907301).
Snapshot `/v/backups/voyager-stack-20261204-0557` verified: 26 files,
**1,668,339,480 bytes, 0 SHA256 mismatches**; manifest `5c281a07`.

## How close to a full driver (context)

- 580.178.04 closed-world ledger: **2540 ported / 76 partial / 0
  missing** (97.1%). The 76 partials are display (66 NVKMS + 10 DRM).
- V100 compute is effectively full: 77/77 CUDA parity, 0 diffs on
  PyTorch/NCCL/llama.cpp, NVML/video/P2P/NVLink, 184/192 first-open
  engines.
- Functional gaps: display/3D (~quarter), V/F above 1290 (this work),
  multi-arch silicon validation.

## Next

1. `window16.sh`: late SET with sanity off, the one variable against
   window15. Stop on the first AER.
2. `window16.sh 1 9 1` (same + `volt_sanity=1`) only if 16 is clean.
3. If 16 AERs, the THERM/CLK prefix is implicated; wait for
   Cool3reeze's #39-258 fields and build the THERM group entries.
4. Copy-out stays **off**: the reference shape and ours differ only in
   the header slots/mask, and the ucode's 8-slot status path cannot
   represent the four-device (16-slot) mask. The power read is out of
   scope for the voltage goal.
5. CLK class 5 is resolved to `0x20220` (`_nv020035rm` is dead); CLK
   func 3 is `_nv012608rm` (unit `0x0d`, len `0x24`).
6. Use the local ucode to decode the VOLT func-2 handler if window16
   still AERs; no hardware is needed to read it.
7. Operational checklist: `reports/window16-checklist.md` (module hash,
   expected statuses, stop rules).
