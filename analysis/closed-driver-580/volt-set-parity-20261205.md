# VOLT SET parity: the VBIOS rail index and D[0x10e4] are not the mismatch

Date: 2026-12-05. Offline test against the card's own stock capture and the
GPU0 runtime oracle. No hardware window; GPU1 is `dead0007` awaiting a cold
boot.

## Test 1 — stock rail boardobj vs the branch writer

The VBIOS `P[20]` voltage-device table is at ROM `0x33a40` (tag `0x10`,
header `0x0a`, record `0x1c`, count 4). The separate `P[0x68]` VOLTAGE RAIL
table is not decoded by envytools on this GV100 ROM (it reports version
`0x0`), so the authoritative output is the stock rail boardobj the card
actually left in the super-surface, in the seed region at `0x1e5770`
(class `0x12`):

```
+0x20: 02 00 00 00   type 2 rail entry
+0x28: ff ff 02 00   +0x08 = 0xffff, +0x0a = 2
+0x2c: 03 00 ff ff   +0x0c = 3,      +0x0e = 0xffff
+0x30: 00 00 ff 01   +0x12 = 0x01ff
+0x38: 01 00 00 00   +0x18 = 1
+0x3c: bf 00 00 00   +0x1c = 0xbf
+0x5d: 01            +0x3d = 1
+0x66: ff ff ff ff   +0x46 = 0xffffffff
```

`write_volt_rail_logic_entry` (`pmu_volt.rs`) emits exactly these fields. The
stock card's own seed therefore agrees with the synthesized writer on the rail
entry, including the `0xbf`/`0x01` bytes the nvgpu GV100 rail struct describes
as the power-equation slots. The VBIOS `volt_scale_exp_pwr_equ_idx` is not
mismatched on this card.

## Test 2 — stock VOLT SET request vs `rail_request`

The GPU0 runtime oracle has 161 `unit 0x0e func 0x02` posts. The first raise
(t=1.036 s) is:

| record | target (+0x1c) | floor (+0x20) |
|---|---:|---:|
| 365 | 693,750 | 693,750 |
| 382 | 718,750 | 693,750 |
| 406 | 731,250 | 731,250 |

Every request carries client `1` at `+0x10`, `input[0]=1` at `+0x14`, rail
index `0` at `+0x18`, target at `+0x1c`, floor at `+0x20`.
`rail_request` emits exactly that: `out[0x10]=1`, `out[0x14]=1`, target at
`0x1c`, floor at `0x20`. Byte layout matches.

The stock driver **ramps** the rail in 12.5–18.75 mV steps; the floor is the
previous target (or the target on the first/last step). `stock_vf_change`
currently sends one SET with the fixed-domain floor. That is the remaining
VOLT-SET difference, not a VBIOS-index mismatch.

## Test 3 — the `D[0x10e4]` guard

`pmu_ls.clean`:

- `0x1031`: `st b32 D[0x1d88] $r1` — save the message pointer.
- `0x1033`/`0x103c`: `D[0x10e4] = *(message+0x10)` — the RPC context.
- `0x243f2`, `0x2455c`, and the sibling sites: compare the handler's saved
  context to `D[0x10e4]`; mismatch calls `0x1d82` (teardown/halt).

The stock VOLT SET's `+0x10` is `1`; `rail_request` also writes `1`. The guard
is satisfied for this request. The W2 bare-SET halt is not a header-context
mismatch; it is a bare/one-step SET without the stock five-command change and
its floor/ramp.

## Conclusion

- The expert's VBIOS rail-index hypothesis is **negative** on this card: the
  seed's stock rail entry matches the branch writer, and the SET header matches
  the stock trace.
- The actionable VOLT-SET gap is the stepped ramp. Add it to
  `stock_vf_change` after the VFE is open; the stock trace gives the step
  targets and floors.
- The VFE/Perf Load remains the gate to any of this on silicon.

Evidence: seed `/lib/firmware/nvidia-rs/pmu-seed/0000-03-00.0.bin`, ROM
`analysis/vbios/NVIDIA.TeslaV100.32768.180223.rom`, oracle
`.cache/driver-qa/gpu0-oracle-20261205-101728.jsonl`,
`.cache/driver-qa/pmu/pmu_ls.clean`.
