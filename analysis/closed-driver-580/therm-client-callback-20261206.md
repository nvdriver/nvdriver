# Class-0x25 INIT client callback decode (2026-12-06)

Evidence base:

- Unstripped 580.178.04 module `target/stock-580-kmods/nvidia.ko`
  (`readelf -sW` addresses below), decompiled in the `gv100-580` Ghidra
  project with `analysis/closed-driver-580/DumpThermClient.java`
  (dump: `/home/master/analysis/ghidra-gv100/therm-client-dump.txt`).
- The 2026-12-05 first-open VFIO trace decoded to
  `analysis/closed-driver-580/stock-posts-20261205.json`
  (raw `reports/vfio-region-0000_03_00_0-stock.trace`).
- The 2026-12-04 super-surface captures under `/home/master/analysis/vbios/`
  and the per-BDF GPU1 seed
  `/lib/firmware/nvidia-rs/pmu-seed/0000-03-00.0.bin`
  (sha256 `8196048…`, the W10 seed).

The queue helpers `_nv052999rm` (register), `_nv053004rm` (mark-and-fire) and
`_nv053003rm` (release/decrement) are already decoded in
`init-client-loop.md`. This note decodes the **class-0x25 client callbacks**
and the **group post path**, which is what the 2026-12-04 handoff left open.

## 1. Registrar `_nv059142rm` (`.text 0xa8f440`, 0x222 bytes)

Disassembly (`objdump -dr`):

```
r13 = *(gpu + 0x2120)                  ; PMU object
[stack] = *(gpu + 0x1ed8)              ; platform object
r15 = _nv005245rm(*(*(client+0x110)+0x10), _nv003278rm)
_nv017883rm(buf, 0x40)                 ; clear 64-bit mask
_nv017897rm(buf, 0x40, 0x22)           ; set bit 34
_nv017897rm(buf, 0x40, 0x03)           ; set bit 3
_nv052999rm(*(gpu+0x4118), _nv016254rm, buf, client+0x7770)

_nv017883rm(buf, 0x40)                 ; clear
_nv017897rm(buf, 0x40, 0x23)           ; set bit 35
if (pmu && *(u8*)(pmu+0x58b) && [gpu+0x1ed8] &&
    *(u8*)([gpu+0x1ed8]+0x218))
    _nv017897rm(buf, 0x40, 0x11)       ; optional bit 17 (VOLT DEVICE)
if (r15 == 0 || r15->vtbl[0x18](r15, buf) == 0)
    _nv052999rm(*(gpu+0x4118), _nv016255rm, buf, client+0x7778)
...
if (pmu && *(u8*)(pmu+0x453) && !*(u8*)(pmu+0x50))
    *(u8*)(client+0x355) = 1
```

Confirmed:

| node | deps | callback | out-slot |
|---|---|---|---|
| primary | `{34, 3}` (bit 34 set first) | `_nv016254rm` | `client+0x7770` |
| copy | `{35}` + optional `{17}` | `_nv016255rm` | `client+0x7778` |

The optional bit 17 gate is `pmu+0x58b` **and** the `gpu+0x1ed8` object is
present **and** `*(u8*)([gpu+0x1ed8]+0x218) != 0` — this is what
`class25_copy_deps(copy_after_volt, extra)` models. The pre-copy hook is an
object obtained from the client's `+0x110` parent; its vtable `+0x18` is
called with the mask buffer before the copy node is registered. After
registration `client+0x355` is set when `pmu+0x453 && !pmu+0x50`.

## 2. Primary callback `_nv016254rm` (`.text 0xa904a0`, 0x2f5 bytes)

`fn(gpu, flag)`; `r14 = pmu = *(gpu+0x2120)`, `r13 = client =
*(gpu+0x2078)`, global object pointer `r15 = _nv029075rm` (checked non-null,
its `+0x61` byte is the gate below).

`flag == 0` (client-walk / release path):

```
_nv053003rm(*(gpu+0x4118), 0x23)
```

`flag != 0` (the fire path, `fn(*(container+0x80), 1)`):

1. `pmu+0x938 || pmu+0x94b` -> `_nv059383rm(gpu, client)` (error checked).
2. `_nv059108rm(gpu, client)`; if true -> `_nv059315rm(gpu, client)`.
3. `pmu+0x97b` -> `_nv059145rm(gpu, client)` (error checked).
4. `pmu+0x99b` -> `_nv059148rm(gpu, client)` (error checked).
5. If `*(u8*)(global+0x61)` and (`client+0x34f` or `_nv059100rm(gpu, client)`):
   `[client+0x160](gpu, client)`.
6. **Unconditionally** `[client+0x2f8](gpu, client)` — the clock-apply hook
   (`analysis/closed-driver-580/init-client-loop.md` calls it
   `[clock+0x2f8]`; it is a function pointer inside the THERM client object).
7. `_nv053004rm(*(gpu+0x4118), 0x23)` — marks bit **35**, releasing the copy
   node and the class-0x24 node `{21,35}`.

Every failure logs `_nv047869rm` + `_nv046747rm` and returns the status; the
clock apply is not rolled back.

## 3. Copy callback `_nv016255rm` (`.text 0xa8f120`, 0xfe bytes) and
`_nv016252rm` (`.text 0xa8eff0`, 0x12c bytes)

`_nv016255rm(gpu, flag)`:

```
pmu = *(gpu+0x2120); client = *(gpu+0x2078)   ; both required
if (*(u8*)(pmu+0x976) == 0) return 0
return _nv016252rm(gpu, flag)
```

`_nv016252rm(gpu, flag)`:

```
pmu = *(gpu+0x2120)
if (*(u8*)(pmu+0x9a2) != 0) return 0
if (*(u8*)(pmu+0x976) == 0) return 0x6d
memset(buf, 0, 0x18); memset(buf, 0, 0x10)
buf[0x10] = flag
*(u16*)buf = 0x1400          ; [0]=0, [1]=unit 0x14
buf[2] = 0x0b                ; func 0x0b
_nv052461rm(gpu, *(pmu+0xf68), buf, 0x14, 0, 0, 1)
```

So the class-0x25 copy node posts **unit 0x14 / func 0x0b / length 0x14 /
byte[0x10] = flag** when `pmu+0x976 != 0` and `pmu+0x9a2 == 0`. The 2026-12-05
trace contains **no** func-0x0b post, so one of those gates is closed on this
card; the copy node fires and does nothing visible.

## 4. The group post is descriptor-driven, not a node

The class-0x25 constructor `_nv059442rm` registers two descriptors with
`_nv017931rm`: primary `obj+0xa8` (0x20 slots, 0x220, surface `0x3c8c0`) and
copy-out `obj+0xc0` (0x10/0x20, 0x410, surface `0x41d20`). The generic group
framework installs the post handlers:

`_nv017916rm` (`.text 0x969…`) writes the method table:

| offset | handler | role |
|---|---|---|
| `+0xd8` | `_nv017942rm` | |
| `+0xe0` | `_nv017935rm` | |
| `+0xe8` | `_nv017941rm` | |
| `+0xf0` | `_nv017934rm` | |
| `+0xf8` | `_nv017945rm` | |
| `+0x100` | `_nv017944rm` | **post primary** |
| `+0x108` | `_nv017936rm` | **post copy-out** |
| `+0x110` | `_nv017917rm` | |
| ... | ... | |

`_nv017944rm(obj, x)` (`.text 0xaab…`, 960 bytes):

1. Validates `obj+0xa0` (unit) and `obj+0xa2` (request byte) are not `0xff`,
   `obj+0xaa != 0`, `obj+0xb8 != 0`.
2. Sets `obj+0xa8 = 1` (in-progress), calls the fill callback through
   `*(obj+0xb8)`.
3. `_nv012207rm(obj+0xa8, container, 0)` — post primary, copy flag 0.
4. Clears `obj+0xa8`.

`_nv017936rm(obj, x)` is the same shape against `obj+0xc0` and calls
`_nv012207rm(obj+0xc0, container, 1)` — post copy-out, copy flag 1.

`_nv012207rm` (`.text 0x969760`):

```
memset(desc, 0, 0x18)
buf[0]  = 0
buf[1]  = obj+0xa0          ; unit (0x14)
buf[2]  = obj+0xa2          ; request byte (0)
buf[0x10] = *(obj+3)        ; class
buf[0x11] = copy_flag       ; <-- the third argument
_nv052565rm(surface, size, 0)          ; flush primary
_nv052461rm(0x14, buf, count, 0)       ; submit 0x14-byte request
if (copy_flag)
    _nv052565rm(surface, size, 1)      ; flush copy-out
```

**Wire layout:** `[1] = 0x14` unit, `[2] = 0` function, `[4] = 0x1b` status
preset (transport), `[0x10] = class`, `[0x11] = copy flag`. The wire length is
always `0x14` (`_nv052461rm(0x14, ...)`), independent of the descriptor's
buffer size.

### Trace correlation

| trace seq | request | meaning |
|---:|---|---|
| 24 | `00 14 00 00 1b … 25 00` | class 0x25 primary (copy 0) |
| 25 | `… 22 00` | class 0x22 primary |
| 26 | `… 23 00` | class 0x23 primary |
| 27 | `… 24 00` | class 0x24 primary |
| 42 | `00 0d 00 00 1b … 05 01` | CLK class-5 **copy** (VF status) |
| 44 | `00 14 00 00 1b … 23 01` | THERM class-0x23 **copy** |

The class-0x25 copy-out is never posted; its copy node only runs the func-0x0b
path above. The late class-5 / class-0x23 copy posts are the generic
`+0x108` copy handler for those classes, not class-0x25.

## 5. Class-0x24 node `_nv059214rm` (`.text 0xaa5df0`, 1118 bytes)

Two registrations, selected by `pmu+0x80b`:

| gate | deps | callback | out-slot |
|---|---|---|---|
| `pmu+0x80b == 0` | `{35, 21}` + optional `{9}` when `client+0x7325 != 0` | `_nv016309rm` | `client+0x7350` |
| `pmu+0x80b != 0` | `{15}` | `_nv016310rm` | `client+0x7358` |

`_nv016309rm` (`.text 0xaa56e0`): if `pmu+0x981 == 0` return 0; else call
`_nv059147rm(gpu, client, flag)` — the THERM **func 2** builder — and on
success store `client+0x7326 = flag`. The trace's unit-0x14 func-2 post
(seq 63, payload 1) is this callback; it is absent from the first cycle
because the `pmu+0x981` gate is closed there.

`_nv016310rm` (`.text 0xaa55d0`): walks the `client+0x730c` bitmask, gets each
instance via `[client+0x71d0](client+0x7198, i)` and calls
`[instance+0xf8](gpu, client, instance)`; it posts no PMU command.

This extends `class24_post_deps()` (which is the path-A `{21,35}` mask) with
the optional bit 9 and the alternate `{15}` path.

## 6. Class-0x25 entry geometry vs the captures

Confirmed geometry (constructor `_nv017931rm` calls and the six callbacks):

| group | header | entries | total |
|---|---|---|---|
| primary | `0x20` bytes | `0x20 × 0x10` | `0x220` |
| copy-out | `0x10` bytes | `0x20 × 0x20` | `0x410` |

`_nv017920rm` is the generic entry filler: it writes `entry[0] =
container[2]`, then walks the container entries through the descriptor
callbacks. `_nv016250rm` (primary filler) writes `entry[8] = client+0x7730`
after `_nv017920rm` returns 0; `_nv016243rm` (copy filler) writes
`entry[0xc] = client+0x7730`, `entry[0x10] = client+0x7734`, gated on
`pmu+0x97b`.

The captures show:

- `fresh-init-gpu0.bin`, surface `0x3c8c0`: header
  `01 ff 25 00 01 00 00 00 01 00 00 00 e0 a5 01 00`, `0x0c` padding zero,
  entry 0 = `01 00 00 00 …`, rest zero. The VBIOS table-0x12 pointer
  `0x1a5e0` is in the **header `+0xc`**, not in an entry. The `01` is the
  `container[2]` byte written by `_nv017920rm`; `entry[8]` is zero because
  the container's entry list is empty in this INIT pass (the filler path did
  not run).
- GPU1 seed, region `0x3c8c0/0x21`: exactly those 33 bytes (header + one
  entry byte), byte-identical to the GPU0 dump. The seed covers the primary
  prefixes only; copy-outs are PMU output and are not seeded.

## 7. Buffer sizes vs wire length (class 0x23)

The captured heap element sizes are `request + 0x14`:

| class | `GROUPS.request` | expected heap | captured heap |
|---|---:|---:|---:|
| 0x25 | 0x34 | 0x48 | 0x48 |
| 0x22 | 0x34 | 0x48 | 0x48 |
| 0x23 | 0x164 | 0x178 | **0x58** |
| 0x24 | 0xa4 | 0xb8 | 0xb8 |

The wire length is `0x14` for all four (`_nv012207rm` passes `0x14` to
`_nv052461rm`), so this is **not** a wire mismatch. The `0x164` is best read
as a **buffer-size hypothesis** in `GROUPS`, not a proven wire or heap size:
it disagrees with the captured `0x58 = 0x44 + 0x14`, and it still has to be
reconciled against the driver's first-open table before it is used for buffer
sizing.

## 8. Consequences for the port

- `pmu_therm_clk::class25_primary_deps()` (`{3,34}`) and
  `class25_copy_deps()` (`{35}` + optional 17) match the disassembly exactly,
  including the registration order.
- `pmu_therm_clk::class24_post_deps()` is the path-A mask `{21,35}`. Add the
  optional `{9}` (`client+0x7325`) and the alternate `{15}` (`pmu+0x80b`)
  variants; see the code helpers added with this note.
- The class-0x25 group SET is not fired by a node: it is the generic
  descriptor post `_nv017944rm` -> `_nv012207rm(..., 0)`. A flat START order
  reproduces the wire order, but the release points come from the node masks.
- The copy-out group posts carry request `[0x11] = 1`; the primary posts
  carry `0`. The class-0x25 copy node has no group post at all.

## 9. Open items

- The identity of the `[client+0x2f8]` clock-apply hook and the optional
  `[client+0x160]` hook (the store sites were not located; they are set by
  the THERM unit client constructor, not by `_nv059442rm`).
- `_nv017920rm`'s exact entry walk (why `entry[8]` stays zero at INIT while
  the fill callback is registered).
- The caller of the generic `+0x100`/`+0x108` post slots (the group walk;
  `_nv017917rm` is the likely iterator).
- The class-0x23 copy post's caller attribution (same generic copy path,
  callback not yet pinned).

No hardware was used; all evidence is static or from the existing captures.

## 10. External cross-checks (2026-12-06 forum sweep)

See `forum-research-20261206.md`. Two findings matter here:

- An upstream comment (`open-gpu-kernel-modules#1307`) reports that the Xid 62
  payload is a PMU crash record (PC + return addresses), with the trailing
  `0x00000011 0x00000000` as the EXCI/DBG pair. **The exact word mapping is not
  yet proven for a V100 line**; capture the full `NVRM: Xid ... 62, w0 … w7`
  line on the next halt and validate the indices before relying on them.
- The Chinese VBIOS research sets 1785 MHz / measures 1777 MHz on an
  SXM2-16GB at factory voltage through the XBAR field. It is a
  benchmark/fallback for the PCIe card, not a replacement for the PMU VOLT
  path.
