# Status spaces: NV_ERR vs FLCN (W4-W8 re-decode)

Date: 2026-12-05. Source: 580.178.04 `nvstatuscodes.h`
(`.cache/nvidia-580.178.04/extracted/kernel/common/inc/nvstatuscodes.h`),
`nvdriver-voyager/src/nvidia/kernel/pmu_bringup.rs`, and the W4-W8
`/home/master/.cache/driver-qa/` logs.

## The two spaces

The 32-bit values in the first-open notes are **host `nv_status` words**
(`NV_ERR_*`). The `0x8000_0000` bit is our own failure marker:

```rust
Err(status) => 0x8000_0000 | status.0
```

The `flcn_status` u8 in an RPC reply header is a different table
(`flcnretval.h`, not shipped in the open modules). Decoding the 32-bit
words through FLCN produces nonsense (`0x56` -> VPR handoff, `0x40` ->
power-device tampered). Do not mix them.

## Confirmed values

| word | NV_ERR | header line | meaning |
|---:|---|---:|---|
| `0x1D` | `NV_ERR_INVALID_ACCESS_TYPE` | 58 | access type not allowed |
| `0x2A` | `NV_ERR_INVALID_FUNCTION` | 71 | called function is not valid |
| `0x40` | `NV_ERR_INVALID_STATE` | 93 | generic invalid state |
| `0x56` | `NV_ERR_NOT_SUPPORTED` | 115 | call not supported |
| `0xFFFF` | `NV_ERR_GENERIC` | 28 | generic failure |

## Context, not just the table

- `535600e5 0000021d` is the **PERF 2 skip note**, not a status. The skip
  branch notes `NOTE_STOCK_VF + 0xe6, 0x200 + index`; `0x21d` = `0x200 +
  0x1d`, i.e. START step 29 (PERF 2). `0x1d` is an index.
- `564f031d 80000056` -> PERF 2 at stage `0x31d` ->
  `NV_ERR_NOT_SUPPORTED`.
- `564f031e 80000040` -> the next stage -> `NV_ERR_INVALID_STATE`.
  The `0x40` follows the `0x56`, so the W6 "transport invalid state"
  reading stands. Path B (the missing I2C/InfoROM power-device
  descriptor) is **not** implicated by `0x40`.
- `4e440012` / `4e440016 0000002a` are memory-descriptor notes
  (`1ffff000`, `0x2a`), not PMU statuses. `0x2a` as a status is
  `NV_ERR_INVALID_FUNCTION`, which fits PERF 2 being rejected because
  the Perf Load state is absent. It is not a secure-bus failure.
- `0xd6` is not in `nvstatuscodes.h`. The W4B group-post value needs its
  exact trace context before it can be classified; do not call it
  `FLCN_ERR_MEMERR_ERROR_VIOLATION` from the FLCN table.

## `0x1f` in `stock_vf_begin`

`stock_vf_begin` calls `runtime_pmu_volt_query_logic_rail_raw` first and
it succeeds (`e7 000af79e` = 718,750 uV; `e8`/`ec` recorded). The `0x1f`
is `stock_vf_plan`'s own `bad = NvStatus::INVALID_ARGUMENT` when
`parse_limits` or `select.finish` fails on the **empty class-5 curve**.
`stock_vf_begin` catches it, notes `ef=1`, and returns the boot fallback
(Ok, `vfe_started: false`). It is not a GET_VOLTAGE argument error: the
rail GET returned microvolts. Do not change the `volt_domain` or the RPC
length on this evidence; the curve is the oracle.

## E32 header

The W8 capture `01 ff 12 00 01 00 00 00 01 00 00 00 00 00 00 00` is:

```
cmd=0x01 pad=0xff class=0x12 pad=0x00 count=1 (u16 at +4)
pad(2) mask=0x00000001 (u32 at +8) pad(4)
```

Class is `body[2]`, not `body[0]`; count is u16 at `body[4]`; mask is u32
at `body[8]`. The branch's seed parser already checks `bytes[2] ==
class`, which is correct; any decoder that prints `body[0]` as class and
`body[1]` as GRP_CMD is wrong.

## Units and classes

- `0x0c` is the VFE/InfoROM client (`_nv059935rm`, surface `0x43a60`),
  not CLK. CLK is `0x0d`.
- PMGR classes: `0x26`, `0x27`, `0x28`, `0x29`, `0x2a` (the five
  `GROUPS` entries; `0x2a` at surface `0x1b6e0`).
- Perf class `0x1c` is the VFE var group at surface `0x1d1130`
  (`_nv050927rm`/`_nv050923rm` in the command table). The boardobj class
  and the group class are different enumerations; keep them separate.

## Tool

`tools/pmu-status-decode.py`:

```sh
tools/pmu-status-decode.py 80000056 80000040 8000002a   # NV space, strips 0x80000000
tools/pmu-status-decode.py --space flcn --flcn-table table.txt 56
tools/pmu-status-decode.py --e32 01ff1200010000000100000000000000
tools/pmu-status-decode.py --units
```

Bare values are hex by default (the logs print them without `0x`); pass
`0x...` explicitly or `--base dec` for decimal.
