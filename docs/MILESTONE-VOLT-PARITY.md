# Milestone M1 — Uncap: PMU-driven V/F parity on the PCIe V100

Status: active (started 2026-12-04)
Tracking issue: [#543](https://github.com/nvdriver/nvdriver/issues/543)
Branch: `voyager/safe`

## Objective

Make the open driver reach stock P0 through the stock PMU sequence: the nine
INIT groups, the Therm/Clock client loop and the late VOLT SET ordering, so the
card runs **1380 MHz at the stock rail** instead of the 1290 MHz fallback.

The group bytes are already done (nine groups byte-identical to stock, class
`0x25` captured). What remains is the client loop that posts Therm/Clock, and
the SET ordering that the PMU accepts.

## Definition of done

All gates are binary.

| # | Gate | Evidence |
|---|---|---|
| 1 | INIT client loop posts Perf 1-4, Pmgr 6-9, VOLT 17-19, **Therm 22-29**, **CLK 30-37**, Perf 38 through `_nv053004rm` + the client vtable `+0x68`; no direct-function shortcuts | dmesg stage log, `CMDSTEP` status 0, `CPUCTL 0x60` |
| 2 | THERM `0x22`/`0x23`/`0x24` emitted from a **stock capture**, not inference; class-`0x25` request/callback decoded | capture sha256 + `emit_therm*` unit tests |
| 3 | Late VOLT accepted: func-5 sanity, then func-2 SET `650000 -> 737500 -> 718750` uV, each beside CLK `0x0b`, at the traced `#245-#259` points | no halt, no AER, `CPUCTL 0x60` |
| 4 | Applied 1380 MHz under load; `ClientVoltRailsGetStatus` rail `775000` idle / `781250` loaded (+-6250 uV) | `nvidia-smi` + NVAPI sample |
| 5 | Same-host stock A/B (1,875-token q4_0 prompt, 3 interleaved reps, 100 ms sampling): prefill within 1-2%, decode within 1%, output byte-identical | CSV + report |
| 6 | Gate 31 PASS, no Xid, no taint, ECC unchanged | `validate_all.sh`, `sm70-guard.sh` |

## Workstreams

### A — INIT client loop (offline)

- [ ] Decode the class-`0x25` request: `_nv059142rm` node flow, `[obj+0x7770]`/`[obj+0x7778]`, callbacks `_nv016254rm`/`_nv016255rm`, surface `0x3c8c0`/`0x220` + copy `0x41d20`/`0x410`.
- [ ] Emit the class-`0x25` post/request alongside `emit_class25`; unit test.
- [ ] Therm `0x22` (`0x394b0`/`0x3dd30`), `0x23` (`0x3c4b0`/`0x43850`), `0x24` (`0x3cae0`/`0x42130`): constructor + emitter once captured (workstream B).
- [ ] CLK classes 1-6 group posts (`0x0d` unit); class-5 surface `0x20220`.
- [ ] Register all groups with the client so `_nv053004rm` dispatches them; keep direct unit commands only as fallback.

### B — Sibling capture (owner window)

- [ ] `bar2_poll2` at super-surface base `0x8000`, fresh-INIT zero transition.
- [ ] Capture THERM `0x22`/`0x23`/`0x24` primaries + copies and the five CLK classes.
- [ ] Diff capture vs RE surfaces before any emitter bytes are trusted.

### C — Silicon proof (owner windows, route down)

- [ ] Cold boot; groups + LOAD + GET; `volt_groups=1 volt_auto=0`, copy-out off.
- [ ] Late SET (`volt_set_late=1`, `volt_sanity=1`), rail read, then `volt_auto=1` and
  `v100_p0_gpc_ndiv=184` (the driver picks the card's own curve point; CMDSTEP
  `0x60`/`0x61` name the entry and microvolts, `0x62` means no pick).
- [ ] Load test and rail sample; cold power off on any halt, park on `414300ff dead0007`, no warm rebind.

### D — Publish

- [ ] #367-style stock A/B on the same host.
- [ ] `reports/volt-parity-*.md`; PR #534 body update (optionally mark ready for review).
- [ ] Results in #353, #367 and this issue.

## W2 window (2026-12-04): groups accepted, bare SET halts

Two GPU1 runs on module `7894ff9e...` (GPU0 stock, route down,
`v100_pmu_power=0` to avoid the known PERF-group `0xd6`).

**Run A — auto pick.** `volt_auto=1 v100_p0_volt_uv=0`. The pick logged
`CMDSTEP unit=0xe func=0 step=0x62 status=0x564` (target 1380 MHz, no
curve), so `auto_volt_target_uv` returned 0 and the VOLT path was never
posted. The class-5 copy-out at `0xb8c50` is absent unless the PERF groups
run; the W1 stock capture has it only after the full INIT. P0 stayed
1290 MHz / VID duty `0x43`.

**Run B — explicit per-card rail.** `v100_p0_volt_uv=781250 volt_auto=0
volt_set_late=1 volt_sanity=0`.
- VOLT DEVICE/RAIL/POLICY + LOAD + GET accepted: `load=0x0 get=0x0`,
  `set=0xffff`, rail `718750`, period 160.
- The bare func-2 SET failed in the reply wait:
  `CMDSTEP unit=0xe func=0x2 step=15 status=0x56`, then `set=0xd6`.
- The PMU halted on it: IRQSTAT `0x11`, CPUCTL `0x50` (halt bit),
  EXCI `0x11`, PC15 `0x2455c`, PC0e 0.
- P0 stayed 1290 MHz / `0x43`.
- Unload was clean (`41430076 = 0`, no `dead0007`). The stock rebind then
  failed `RmInitAdapter (0x23:0xffff:1587)`; a PCI bus reset of
  `0000:03:00.0` (`FLReset-`, `reset_method=bus`) recovered the card and
  the route.

Conclusion: the VOLT groups, LOAD and GET are accepted; the SET must be
sent inside the stock five-command change (`CLK 0x0a` off/on, `CLK 0x0b`
domains, then SET). `pmu_volt_path::build_step` is implemented and tested
but **not wired** into `runtime_pmu_volt_set_only`, which sent the SET
alone. The remaining blocker for `CLK 0x0b` is the entry values
(`[obj+0x74]`, `[obj+0x50]`, `[obj+0x5b]`); no bare-SET retry is allowed.

## Next gates (offline-first, 2026-12-04)

Three findings narrow workstream B. First, the THERM `0x22/0x23/0x24`
primaries and all six CLK groups are already populated in the W1
`fresh-init-gpu0` capture (`0x3c4b0` count 16, `0x394b0` count 29,
`0x3cae0` count 2; CLK 1-6 counts 10/23/7/9/132/9), so their emitters can
be built and byte-tested against an existing oracle. Only the copy
buffers (`0x43850`, `0x41d20`, `0x42130`) are zero and need a timed
capture. Second, the board power triplet `100,000 / 250,000 / 250,000` mW
exists both in the capture (class-`0x29` entry 2, `0x1c158`) and in the
VBIOS policy table (slot `0x2c`, type-`0x01` entry at live `0x32a1f`),
so no window is needed to source it. Third, `PowerCapGovernor`'s
`max_tdp_mw = 300_000` is a live open-loop bug: with the real 250 W
limit it allows only 75% of the NAFLL span.

Each gate is binary and leaves the full gate green.

- [ ] **G1 board power limit.** Parse the VBIOS policy type-`0x01` entry
  (`board_power_limit`), store it per GPU, and construct
  `PowerCapGovernor` from it instead of `300_000`; fall back to 250,000
  only when the table is absent. Tests:
  `board_power_limit_matches_the_reference_vbios_when_fixture_present`
  (and the capture at `0x1c158` when both fixtures are present),
  `board_power_limit_refuses_a_malformed_policy`,
  `open_loop_at_the_board_limit_keeps_the_target`.
- [ ] **G2 halt watchdog.** Classify the recorded halt signatures
  (`IRQSTAT`/`CPUCTL`/`EXCI`/`DBG`, PC `0x0e`/`0x15`, `$r12` word) and
  forbid rebind on `dead0007`. Tests:
  `classifies_the_recorded_halt_signatures`,
  `dead0007_forbids_rebind_and_warm_reset`,
  `unknown_signature_fails_closed`,
  `halt_clear_stays_off_by_default`.
- [ ] **G3 THERM `0x22/0x23/0x24` emitters.** Build each group from the
  VBIOS; copies stay driver-side. Tests:
  `therm_groups_match_the_fresh_capture_when_fixture_present` (byte
  compare at `0x3c4b0`, `0x394b0`, `0x3cae0`),
  `therm_group_emitters_refuse_missing_tables`,
  `therm_copy_regions_are_not_written`.
- [ ] **G4 CLK 1-6 emitters.** Same oracle at
  `0x79d30/0x7f3f0/0x79500/0x7ebc0/0x8a370/0x7cfa0`. Tests:
  `clk_groups_match_the_fresh_capture_when_fixture_present`,
  `clk_regions_do_not_overlap`,
  `clk_emitters_write_only_inside_their_region`.
- [ ] **G5 fan controller.** Parse P-slot `0x48` (tag `0x10`, header 9,
  entry 5, count 32; channels 1-6, `0x13C0`) and wire the tick with the
  committed profile (100% at >=45 C, not the module's generic
  45/55/83 curve). Tests:
  `fan_config_matches_the_p48_slot_when_fixture_present`,
  `host_profile_is_full_at_45c`,
  `fan_tick_sets_new_bit_and_scales_hi_time`,
  `tach_zero_under_load_forces_full`.
- [ ] **G6 class-`0x25` request + VOLT client walk + SET wiring.** Post
  `0x3c8c0` / `0x220` (+ copy `0x41d20` / `0x410`), drain `0x2f`,
  release node `{47}`, and replace the bare SET in
  `runtime_pmu_volt_set_only` with `pmu_volt_path::build_step` so the
  stock five-command order (`CLK 0x0a` off/on, `CLK 0x0b` domains, SET)
  is used. The W2 halt on the bare SET is the evidence. Tests:
  `class25_post_matches_request_shape`,
  `client_walk_drains_2f_before_47`,
  `early_volt_post_does_not_release_47` on the emitter path,
  `tail_is_dispatched_only_through_the_client`,
  `set_path_never_posts_a_bare_set`.

Order: G1 -> G2 -> (G3 || G4) -> G5 -> G6 -> C. G1-G6 are offline; C
still needs the owner window. Workstream B shrinks to the copy-out
timing capture only.

## Sequencing

A -> gate -> B -> gate -> C -> gate -> D. B is pointless before A (bytes with no
emitter); C is unsafe before B (a wrong Therm group halts the PMU).

## Abort rules

- PMU halt: park, cold power off, no rebind, no warm reset. Two halts on the
  same build: stop and re-RE that group.
- AER after SET: cold cycle, re-check ordering against the trace; do not retry
  the same ordering twice.
- Any ECC SBE/DBE delta: stop and restore the stock route.
- Never exceed stock: 1380 PCIe / 1530 SXM2, 250 W cap, ECC on, no HBM change.
  A single target above stock cancels the milestone.

## Out of scope

- SXM2 1530 validation (no SXM2 card on the test host; M2, community-assisted).
- The 16-slot copy-out shape (closed: faults at `0x1bad0`; not needed for V/F).
- Any tuning above stock, HBM changes, VBIOS edits.

## References

- Issue #353 — VOLT halt mechanism and window results.
- Issue #367 — operator-visible cost of the 1290 cap.
- Issue #526 / PR #405 — PWR_DEVICE group and slot count.
- PR #534 — the branch (draft).
- `analysis/closed-driver-580/therm-clock-init.md`,
  `analysis/closed-driver-580/objvolt-init-port.md`.

## What "free" means

Volta is free when the open driver reaches the same V/F points as stock with
no closed-driver dependency: the nine groups, the Therm/Clock client loop,
the VOLT node (command 47), the five-command change, and the class-5 curve
lookup. The hardware's own power and thermal limits then govern.

This is parity, not overclocking. Above-stock voltage/clock, HBM changes and
VBIOS edits remain separate owner decisions; they are not a side effect of
this milestone.
