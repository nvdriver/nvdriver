# Overnight REA progress (2026-12-03/04)

Autopilot: continuation every 45 min (`aut_23dc31edf001loXU6Rrd7RC6gS`),
wrap-up at 05:30 UTC (`aut_23dc31eec001K8MzX7MJKy2m2F`), both expire
06:00 UTC. Session switched to the `yolo` agent; the switch applies from
the next model call (external directory access is available then).

## 21:20 UTC

Done today:

- #136 reply scanned (Cool3reeze 20:11Z): SET is stock (#259), commands
  17-38, copy-out reference span.
- Posted correction `7391823144` with the `+0x460` reloc evidence and
  three asks.
- SET payload corrected (no +0x20 duplicate); func-5 sanity builder.
- `volt_set_late` / `volt_sanity` params: groups in INIT, SET after
  SEC2/FECS (default off).
- Perf classes corrected to `0x1c,0x1b,0x19,0x1a`; class map for 105
  groups; THERM/CLK surfaces documented; INIT node callbacks resolved.
- Gate: 1331 tests / 0 failed, module
  `c9c4b584e1bca7adf60746ef90565b82db841f17707c5dc6e85da34800b08619`.
- Backup `/v/backups/voyager-stack-20261203-2109` (1.6 G, mirrored).

## Next

1. Verify the backup (`sha256sum -c`) once external access is live.
2. Continue THERM/CLK and INIT-node REA; one fact per commit.
3. Keep the gate green; refresh the backup at 05:30.
4. Morning #136 update.

## 21:25 UTC — backup verified

- `/v/backups/voyager-stack-20261203-2109`: **26 files, 1,668,320,394
  bytes, 0 SHA256 mismatches** on the full tree.
- `manifest/repos.txt`: `nvdriver-voyager|voyager/safe|452295d4|0`.
- Bundle heads present: `master`, `pr-395`, `pr-405`,
  `upstream/pmu-fixes` (and the rest of the refs).
- External `/v` access works under the redteam agent.

## 21:55 UTC — THERM/CLK RPC builders

- Added `pmu_therm_clk`: unit `0x14` funcs 6/0xa/4/0xb/2/5 and unit
  `0x0d` func 0xa, with byte-exact tests. The CLK domain bytes 5/6 match
  the trace's two #35/#36 commands.
- Gate: **1334 tests / 0 failed**, module
  `c9c4b584e1bca7adf60746ef90565b82db841f17707c5dc6e85da34800b08619`.
- Still missing: THERM func 3 (#23), CLK func 0x0b (#258).

## 22:05 UTC — builder sweep

- THERM funcs 6/0xa/4/0xb/2/5 and CLK func 0xa are confirmed builders.
- THERM func 3 (#23) and CLK func 0xb (#258) are not constant-header
  RPCs: no `0x1403`/`0x0d0b` builder exists in the object. They are
  likely built by a generic helper with unit/func arguments. Ask
  Cool3reeze for their non-zero fields.
- Class map secondaries annotated as inferred.

## 23:15 UTC — stock ramp step

- The VFIO #259 first SET is 737,500 uV from 718,750, i.e. an **18,750 uV**
  step (3 x the 6,250 uV VBIOS step), and three SETs reach 768,750.
- `MAX_VOLT_STEP_UV` changed 25,000 -> 18,750; the ramp now emits exactly
  the stock three SETs. Tests pin 737,500/756,250/768,750.
- Raw-ROM `Bit 'P'` slots are packed, not u32 pointers; recorded as a
  negative in `therm-clock-init.md`.

## 23:50 UTC — sanity step + gate

- Func-5 sanity now carries the first ramp step (737,500 uV), matching
  #257 before #259.
- Gate: **1334 tests / 0 failed**, module `c9c4b584...`.

## 22:50 UTC — CLK class 5 size resolved

- `_nv020035rm` (size `0x10110`) has zero references; the live
  constructor is `_nv020041rm` (`0x20220`) in all three `_nv020032rm`
  config branches. Class 5 uses `0x20220`.

## 23:00 UTC — CLK func 3 found; unit ambiguity

- `_nv012608rm+0xad` emits unit `0x0d` func 3, length `0x24` (payload
  +0x10/+0x12 bytes, +0x14 u16=2, +0x18 u32).
- The trace's #23 unit is ambiguous (0x14 vs 0x0d); ask Cool3reeze.
- `_nv053243rm` func 0xb is unit 0x03, not CLK.

## 23:10 UTC — follow-up posted

- #136 comment `7394694772` asks for the #23/#258 unit bytes and the
  #259-#261 `+0x1c` values.

## 23:40 UTC — PMU ucode located

- `/home/master/.cache/driver-qa/pmu/gv100_pmu_ls.bin` + `pmu_ls.clean`
  (5.1 MiB disassembly) exist locally.
- The halt PC `0x1bad` maps to byte `0x1bad0` (16-byte units): a
  `ld b32 $r9 D[0x10e4]` list walk with a bad DMEM pointer; `r14=0xc1dc`
  is that pointer. The copy-out failure is a ucode shape/state problem,
  not the transport. Documented in `pmu-ucode-copyout.md`.
- The VOLT type check at `0x25d80` is a single byte compare with 2.

## 23:50 UTC — ucode VOLT type check clarified

- `volt-region.txt` confirms `0x1e4b50` (VOLT_DEVICE) and `0x1e5770`
  (VOLT_RAIL) in the ucode.
- The `0x25d80` byte==2 check is on the internal request object, **not**
  the surface entry. The stock surface entry byte 0 is 3, matching our
  writer; do not change it to 2.

## 00:20 UTC — copy-out conclusion

- Reference span vs our builder differs only at `+0x04` (8 vs 16) and
  `+0x08` (0x83 vs 0x83ff); the `0xc10` sub-group is identical.
- Count 8 -> 0x56; count 16 -> the `D[0x10e4]` fault. The ucode's
  status path only supports the 8-slot reference shape. Keep
  `v100_pmu_copyout=0`; the power read is not needed for the voltage
  goal.

## 01:00 UTC — checklist + func-2 table negative

- `reports/window16-checklist.md` committed (module hash, expected
  statuses, stop rules).
- The ucode has no absolute pointer table to `0x25d80`/`0x25a24`; the
  func-2 dispatch is relative or built at runtime. A full decode is
  deferred until a window16 AER makes it necessary.

## 01:50 UTC — five VOLT offsets confirmed in the ucode

- All five regions appear in the firmware: `0x1e4b50`, `0x1e5770`,
  `0x1e5360`, `0x1e6da0`, `0x1e6190` (sites `0x25efa`, `0x25e26`,
  `0x2601b`, `0x24e94`, `0x254d6`). The `pmu_objvolt` model is confirmed
  from the firmware side.

## 02:30 UTC — PMGR ucode offsets + repo move

- The ucode also references `0x203b0`, `0x38690`, `0x1b6e0`, `0x132b0`,
  `0x1bcf0` (PWR_DEVICE/PMGR copy-out/first PMGR/PWR_POLICY/
  PWR_CHANNEL), confirming the nine-group surfaces from the firmware.
- The GitHub repo moved to **`nvdriver/nvdriver`** (API ID
  `1474889702`); issue #136 redirects. Use the new URL for the morning
  post.
- No new comments since 00:00Z.

## 03:15 UTC — all THERM/CLK surfaces confirmed in the ucode

- Every primary surface is referenced by the firmware: THERM
  `0x3c8c0/0x3c4b0/0x394b0/0x3cae0` (sites `0x9454/0x8eaa/0x8f7f/0x90a4`)
  and CLK `0x79d30/0x7f3f0/0x79500/0x7ebc0/0x8a370/0x7cfa0` (sites
  `0x26b9b/0x26c71/0x26ae7/0x26a58/0x26d3a/0x26df1`).
- The handlers at those sites are the next place to decode the expected
  entry layout.

## 05:05 UTC — morning update posted

- Posted `7402011984` on `nvdriver/nvdriver#136` with the SET
  reachability, 18,750 uV ramp, late-SET split, firmware-confirmed class
  map, and copy-out conclusion.

## 04:00 UTC — morning comment drafted

- `reports/morning-comment-draft.md` ready for the 05:30 post on
  `nvdriver/nvdriver` (SET reachability, 18,750 uV ramp, late-SET split,
  class/firmware map, copy-out out of scope, two open questions).
- No new GitHub comments.

## 05:10 UTC — wrap-up complete

- Morning update posted: `7402011984`.
- Final backup `/v/backups/voyager-stack-20261204-0515`: 26 files,
  1,668,358,584 bytes, **0 mismatches**; manifest `70654b6d`; module
  inside. Final gate at the same HEAD: 1334/0, module `c9c4b584`.
- The report commit `7e1be70d` (the line pointing at the 0515 snapshot)
  is a post-backup note: the snapshot's manifest is `70654b6d`. Code and
  analysis are complete in the snapshot; the one-line report update is
  in the live repo and will ride the next snapshot.
- Final report `reports/overnight-20261203.md` updated.

## 05:55 UTC — THERM 0x25 entry geometry decoded

- `_nv059442rm` installs six callbacks; the entry maps are
  `base+0x20+i*0x10` (primary, `0x3c8c0`) and `base+0x10+i*0x20`
  (copy-out, `0x41d20`), and the fillers write `entry[8] = obj+0x7730`
  (primary) and `entry[0xc]/[0x10] = obj+0x7730/+0x7734` (copy-out).
- Geometry sums are exact: `0x20 + 0x20*0x10 = 0x220` and
  `0x10 + 0x20*0x20 = 0x410`. The stored slot count is `0x20`; the
  constructor's `0x10` is the lower argument to `_nv017931rm`.
- `obj+0x7730` is the VBIOS table-`0x12` u32; `obj+0x7734` bit 0 is
  the constructed flag set by `_nv059116rm`.
- Documented in `analysis/closed-driver-580/therm-clock-init.md`.
- Posted as `7402907301` on `nvdriver/nvdriver#136`.
- Backup `/v/backups/voyager-stack-20261204-0557`: 26 files,
  1,668,339,480 bytes, **0 mismatches**; manifest `5c281a07`.

## Remaining

1. Cool3reeze's reply on the #23/#258 units.
2. Window16/17 when the user approves; checklist in
   `reports/window16-checklist.md`.
3. The remaining class-0x25 primary-entry fields (`+0..+7`, `+0xc`)
   and the `0x18`-byte source records.
4. Refresh the backup after the next code change.

## Blockers

- None.
