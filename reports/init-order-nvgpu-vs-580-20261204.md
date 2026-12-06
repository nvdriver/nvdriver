# INIT order: nvgpu vs the 580 client loop (2026-12-04)

The 580 posts its board-object groups through the INIT client loop, not through
the per-engine init functions nvgpu uses. The order is observable in the BAR0
trace and differs from both nvgpu orderings; the port must follow the 580.

## 580 observed order (commands 1-45)

From `analysis/closed-driver-580/pmu-implementation-notes.md` §8.4; all requests
are 0x14-byte `BOARDOBJ_GRP_CMD` SETs unless noted.

| # | group | class | surface | engine | local Rust |
|---|---|---|---|---|---|
| 1 | pstate | 0x1c | 0x1d1130 | Perf | `gv100_pmu_tables` |
| 2 | vpstate | 0x1b | 0x1c0200 | Perf | `gv100_pmu_tables` |
| 3 | VFE variables | 0x19 | 0x1a23b0 | Perf | `gv100_pmu_tables` |
| 4 | VFE equations | 0x1a | 0x15a2a0 | Perf | `gv100_pmu_tables` |
| 5 | I2C device | 0x2a | 0x1b6e0 | not established | `gv100_pmu_tables` |
| 6-9 | power equation, sensor, device, policy | 0x26, 0x27, 0x28, 0x29 | 0x1b0d0, 0x132b0, 0x203b0, 0x1bcf0 | Pmgr | `gv100_pmu_tables` |
| 10-16 | unidentified | - | - | - | - |
| 17-19 | VOLT device, rail, policy | 0x13, 0x12, 0x14 | 0x1e4b50, 0x1e5770, 0x1e5360 | OBJVOLT | builders + `pmu_objvolt` gate |
| 20-23 | unidentified | - | - | - | - |
| 24-27 | Therm monitor, device, channel, policy | 0x25, 0x22, 0x23, 0x24 | 0x3c8c0, 0x3c4b0, 0x394b0, 0x3cae0 | Therm | missing |
| 28-29 | unidentified | - | - | - | - |
| 30-34 | CLK classes 1-5 | 0x01-0x05 | 0x79d30, 0x7f3f0, 0x79500, 0x7ebc0, 0x8a370 | ClockManager | missing |
| 35-36 | unidentified | - | - | - | - |
| 37 | CLK class 6 | 0x06 | 0x7cfa0 | ClockManager | missing |
| 38 | unidentified | - | - | - | - |
| 39-45 | group status queries | 0x1a/0x05/0x23 | 0x1d9540, 0xb8c50, 0x3dd30 | Perf/CLK/Therm | missing |

Commands 1-38 run inside the INIT interrupt pass (`_nv051824rm`): the 45-node
queue drain first, then each client's vtable `+0x68`. The VOLT client's `+0x68`
(`_nv060688rm`) drains 0x2f more; the VOLT node is commands 17-19, not a
post-FECS load. The late SET is later still (#259 in the trace).

## nvgpu's order

Two different orders exist in the source, and neither matches the 580:

- `pmu_pstate_init` (allocation/construct): **therm -> clk -> perf -> volt ->
  pmgr -> perf_cf**.
- `nvgpu_pmu_pstate_sw_setup`: **therm -> volt -> perf (VFE var, VFE equ) ->
  clk -> perf_cf**.
- `nvgpu_pmu_perf_sw_setup`: `perf_vfe_var_sw_setup` then
  `perf_vfe_equ_sw_setup`; `perf_pstate_sw_setup` is commented out in this
  branch (GV11B).

So nvgpu's *setup* path is therm/volt before perf, and clk after perf; the 580
posts **perf and pmgr first**, then **VOLT**, then **Therm**, then **CLK**. The
580's Perf order is pstate -> vpstate -> VFE var -> VFE equ, which the #405
`gv100_pmu_tables` builder already follows; nvgpu's own pstate/vpstate setup is
disabled on GV11B, so the source order is not the reference for the 580.

## Consequences for the port

1. Keep the 580 order: Perf 1-4, Pmgr 6-9, VOLT 17-19, Therm 24-27, CLK 30-34
   and 37. `pmu_init_groups` + `gv100_pmu_tables` already cover 1-9; the VOLT
   builders and the `+0x152` gate exist; Therm and CLK are the remaining group
   builders.
2. The PMU may tolerate nvgpu's order for some groups, but OEM parity is the
   580 order; do not "fix" the port toward `pmu_pstate_sw_setup`.
3. Therm/CLK group builders must use the class map surfaces above and be
   validated against a stock super-surface readback before any hardware run.
   The class-5 size is `0x20220` (`_nv020041rm`); the class-2 size is `0xaf80`.
4. Commands 10-16 and 20-23/28-29/35-36/38 are still unidentified; the 45-node
   map (`init-node-map.txt`) has the callbacks but not the client names.

No hardware was used for this comparison.
