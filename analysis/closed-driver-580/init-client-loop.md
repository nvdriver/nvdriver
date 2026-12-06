# INIT client loop (580.178.04): `_nv051824rm` -> `_nv053004rm` -> `_nv052999rm`

Disassembly of the unstripped original object on 2026-12-03 (nm addresses;
Ghidra rebases by 0x3207f0).

## `_nv051824rm` (nm `0x9f6e40`) — the loop entry

```
rdi = gpu/rm object, rsi = PMU object
rdi = *(rdi + 0x4118)              ; the client-list container
esi = 0x2d                         ; node count passed to the poster
call _nv053004rm
if (ret != 0) return ret
r13 = *(pmu + 0x18d8)              ; client list head
while (r13) {
    rax = *(r13)                   ; client vtable
    rdi = gpu; rsi = r13
    call *(rax + 0x68)             ; client init callback
    if (ret != 0) return ret
    r13 = *(r13 + 0x88)            ; next
}
return 0
```

So the OEM order inside the INIT interrupt pass is: **first drain the 45
queued command nodes, then call every client's vtable `+0x68`**. This matches
`volt-init-rea.md`; the loop is two phases, not one flat command list.

## `_nv053004rm` (nm `0x5e78b0`) — node-queue drain

- `si` must be <= 0x3f; the vector lives at `container + 0x48`.
- It resolves/creates the vector entries with `0x40` as the element size
  (`_nv017897rm`), then walks a snapshot of the vector.
- Each node (`0x40` bytes):
  - `+0x08` = count
  - `+0x0c` = index
  - `+0x10` = active flag
  - `+0x18` = the `rsi` value passed to `_nv052999rm` at build time; the
    drain calls it through `__x86_indirect_thunk_rax` when `index == count`.
- For an active node it increments `+0x0c`; `index > count` is an error.
  The call is `fn(*(container + 0x80), 1)`.

Resolved: the `rsi = 0` seen in objdump is an unrelocated immediate.
The instruction is `mov $imm32,%rsi`, and a section-relative
`R_X86_64_32S .text+<addr>` patches the real callback at the immediate's
offset (e.g. `_nv060690rm` at `0x9d7565` carries `.text+0x9d7300` =
`_nv016598rm`). All 54 `_nv052999rm` sites have a real callback; the map
is in `init-node-map.txt`. The two-phase structure (drain the queued
nodes, then client vtable `+0x68` walk) is confirmed.

## The VOLT node callback

`_nv060690rm` builds the VOLT node with `_nv016598rm` (`0x9d7300`).
That callback has two branches on its `esi` flag:

- flag != 0: `_nv060700rm` (the three VOLT group posts), then
  `_nv060702rm` (VOLT LOAD), then `_nv053004rm(container, 7)`.
- flag == 0: `_nv053004rm(container, 7)` first, then `_nv060701rm`, which
  drains six more nodes and calls `+0xe0`/`+0x20` methods on the rail and
  policy sub-objects (`obj+0x400/0x160/0x158`). This second pass is the
  best candidate for the late `VOLT_SET_VOLTAGE`; it runs after the
  groups and LOAD, not with them.

The rail node (`_nv060697rm`) uses `_nv016599rm` (`0x9d7810`), a sibling
with the same flag structure. This is why the SET belongs after the INIT
pass and why window15's SET-at-#21 was too early.

## The client vtable

The VOLT client's vtable is at `.rodata 0x4dc7a60`; its 8-byte entries
include:

| offset | entry |
|---|---|
| `+0x58` | `_nv060690rm` (the node builder) |
| `+0x60` | `_nv060689rm` |
| `+0x68` | `_nv060688rm` |

`_nv051824rm` calls `+0x68`, i.e. `_nv060688rm`. That handler checks
`*(pmu+0xd8c) == 0` through `_nv052305rm` and then drains **0x2f** more
nodes with `_nv053003rm`. So the client walk itself triggers a later
drain, and the VOLT node (`_nv060690rm`, `+0x58`) runs during it. The
initial `_nv053004rm(..., 0x2d)` pass and this `0x2f` pass are distinct;
the stock SET is later still (#259). The port keeps the groups in INIT
and moves the SET after FECS to match that ordering.

## `_nv052999rm` (nm `0x5e7560`) — node builder

- Allocates/zeros a `0x40`-byte node.
- `+0x08` = count from the underlying vector/table, `+0x0c` = 0.
- `+0x18` = the callback pointer (argument `rsi`), not a table.
- `+0x10` = 1 once the node is found/linked; adds it to the container at
  `+0x58` when the search fails.
- The caller (`_nv060941rm` device, `_nv060971rm` rail, `_nv060945rm` policy)
  passes the client's poster callback here.

## Consequence for the port

The stock INIT pass is a **deferred-callback queue** (45 nodes) followed by a
call to each registered client's vtable `+0x68`. Reproducing the OEM V/F path
means creating the client objects and their poster callbacks, not only posting
the surface tables. The VOLT poster `_nv060700rm` is one of those clients
(`+0x152` gate, three `BOARDOBJ_GRP_CMD` posts); Therm/Clock are siblings in
the same list. `_nv053004rm`'s callback indirection also explains why a bare
unit command can be accepted while the same command from the OEM queue is
framed differently.

## Dependency bits (2026-12-04)

The node payload is a **64-bit command-dependency bitmap**, not a delay
counter. `_nv017901rm(buf, 0x40, bit)` tests bit `bit`; `_nv052999rm` stores
`popcount(mask)` at `+0x08`; `_nv053004rm(container, N)` sets bit `N` in the
container's completed bitmap (`+0x48`) and walks the node list: for each
active node, if bit `N` is set in the node mask it increments `+0x0c`, and
when `+0x0c == +0x08` (all dependency bits seen) it calls `[+0x18]`.

Helper identities (580.178.04): `_nv017883rm` clear, `_nv017897rm` set,
`_nv017901rm` test, `_nv017889rm` popcount, `_nv017882rm` AND. `_nv052999rm`'s
first argument is the container, `rsi` the callback, `rdx` the dependency
bitmap, `rcx` the optional out-node.

THERM client node masks:

| node | mask | registered by |
|---|---|---|
| class-0x25 primary `_nv016254rm` | `{3, 34}` (`0x3`, `0x22`) | `_nv059142rm` |
| class-0x25 copy `_nv016255rm` | `{35}` (`0x23`) + `{17}` when the gate is true + caller bits | `_nv059142rm` |
| class-0x24 post (`.text+0xa7dc00`) | `{21, 35}` (`0x15`, `0x23`) | `_nv059214rm` |

So the primary fires when Perf-3 and CLK-34 complete; its callback calls
`[clock+0x2f8]` and then `_nv053004rm(container, 0x23)`, which marks 35 and
releases the copy-out node. Command 35 is the CLK func-0x0a entry, not an
arbitrary delay. `THERM_CLASSES` in `pmu_therm_clk.rs` pins the four class
geometries and `class25_*_deps()` the masks.

## 2026-12-06 decode: the class-0x25 callbacks

Full disassembly and decompiles are in `therm-client-callback-20261206.md`.
The masks above are confirmed, and the callbacks decode as:

- `_nv059142rm` sets the primary mask bit 34 first, then bit 3. The copy mask
  sets bit 35, then the optional bit 17 when `pmu+0x58b`, the `gpu+0x1ed8`
  object and its `+0x218` byte are all set. The copy registration runs after a
  `_nv005245rm` hook object's vtable `+0x18` returns 0.
- `_nv016254rm` (flag 1) runs the gate chain on `pmu+0x938/0x94b/0x97b/0x99b`,
  optionally calls `[client+0x160]`, then unconditionally `[client+0x2f8]`,
  then `_nv053004rm(container, 0x23)` (marks 35). Flag 0 calls
  `_nv053003rm(container, 0x23)`.
- `_nv016255rm` posts unit 0x14 func 0x0b (payload = flag) via `_nv016252rm`
  when `pmu+0x976` is set and `pmu+0x9a2` is clear; no func-0x0b post appears
  in the 2026-12-05 trace, so the gate is closed on this card.
- The class-0x25 group SET is the generic descriptor post `_nv017944rm` ->
  `_nv012207rm(desc, container, 0)`, not a node callback; the copy-out post
  uses `_nv017936rm` -> `_nv012207rm(..., 1)`. Request byte `[0x11]` is the
  copy flag, which explains the late class-5/class-0x23 posts in the trace.
