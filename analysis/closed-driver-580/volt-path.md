# The 580.178.04 VOLT client path (2026-12-04)

The stock driver does **not** post the VOLT groups from a direct unit call.
They are posted by a client node that is released late in the INIT client
loop. This is the missing context behind the early VOLT halt/AER.

## Chain

1. `_nv060690rm` (VOLT client vtable `+0x58`) clears a 64-bit bitmap, sets
   bit `0x2f` (47), and registers
   `_nv052999rm(container, _nv016598rm, mask, obj+0xd0)`.
   So the VOLT node depends on command **47**, not on the nine Perf/Pmgr
   groups.
2. The client init `_nv060689rm` (`+0x60`) / `_nv060688rm` (`+0x68`):
   - gate `obj+0xd8c == 0` via `_nv052305rm` (`sete` on `[rsi+0xd8c] == edx`);
   - `_nv053004rm(container, 0x2f)` / `_nv053003rm(container, 0x2f)`.
   `_nv053003rm` tests bit `N` first and is a no-op if already set;
   `_nv053004rm` sets and drains. Either way, command 47 is marked during the
   client walk, after the initial `_nv053004rm(container, 0x2d)` pass.
3. The node callback `_nv016598rm`:
   - `r14 = gpu+0x20e0` (OBJVOLT object), `r15 = sub+0xc0`;
   - flag `!= 0`: `_nv060700rm` (three group SETs, gated on `obj+0x152`),
     then `_nv060702rm` (VOLT LOAD), then `_nv053004rm(container, 7)`;
   - flag `== 0`: `_nv053003rm(container, 7)` first, then `_nv060701rm` (the
     second pass over the group objects).
4. `_nv060700rm` marks command 6 after the three posts; `_nv060702rm` sends
   the LOAD RPC via `_nv052461rm`; the node marks 7 after LOAD.
5. The late SET is **not** in this callback: `_nv050320rm` installs
   `_nv014814rm` at `obj+0x460`, and `_nv050311rm` case 9 calls
   `_nv060974rm`. That is the much later `#259` path, after the task
   stack/FECS.

## Consequence for the port

`runtime_pmu_volt_init_and_scale` posts DEVICE/RAIL/POLICY + LOAD directly
after the nine groups. That is earlier than the client-loop release and
without the OBJVOLT node state, which is why the PMU halts/AERs on the VOLT
path. The port must reproduce the client loop, or at minimum move the VOLT
post to the equivalent of the 47-drain (after the initial 45-command pass and
the client walk), with the `+0x152` gate set.

The model in `pmu_init_graph::STOCK_VOLT_NODES` pins the two releases:
`{47} -> mark 6` and `{6} -> mark 7`. A direct post at commands 17-19 fires
nothing in the graph, which is the executable statement of the ordering bug.

## Addresses (580.178.04)

| symbol | address | role |
|---|---|---|
| `_nv060690rm` | `0x9d7500` | VOLT node builder, mask `{47}` |
| `_nv060688rm` | `0x9d7700` | client `+0x68`, `_nv053003rm(47)` |
| `_nv060689rm` | `0x9d75f0` | client `+0x60`, `_nv053004rm(47)` |
| `_nv016598rm` | `0x9d7300` | node callback, two-pass flag |
| `_nv060700rm` | `0x9d6c90` | three group SETs, marks 6 |
| `_nv060701rm` | `0x9d6f90` | second pass |
| `_nv060702rm` | `0x9d7220` | VOLT LOAD |
| `_nv052305rm` | `0x9f4310` | `obj+0xd8c == 0` gate |
| `_nv050320rm` | `0x8ac810` | installs `_nv014814rm` at `obj+0x460` |
| `_nv050311rm` | `0x85ac90` | case 9 -> `_nv060974rm` (late SET) |
| `_nv060974rm` | `0x9c5f20` | VOLT SET RPC |
