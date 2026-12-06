# THERM (unit 0x14) and CLK (unit 0x0d) INIT groups

Evidence: Cool3reeze's VFIO trace of stock 580.178.04 (issue #136 comment
`7390853459`), the `_nv017931rm` class map (`group-class-map.txt`), and the
constructor disassembly. Labels: [T] trace, [O] object, [I] inference.

## OEM command order (trace)

```
17-19  unit 0x0e  group SETs classes 0x13, 0x12, 0x14   (VOLT)
20     unit 0x0e  func 3                                (LOAD)
21     unit 0x0e  func 4                                (GET)
22     unit 0x14  func 6
23     unit 0x14  func 3
24-27  unit 0x14  group SETs classes 0x25,0x22,0x23,0x24 (THERM)
28     unit 0x14  func 0x0a
29     unit 0x14  func 4
30-34  unit 0x0d  group SETs classes 1,2,3,4,5          (CLK)
35-36  unit 0x0d  func 0x0a
37     unit 0x0d  class 6 group SET
38     unit 0x13  func 2                                (PERF)
```

The late SET (#259) is preceded by #257 (unit 0x0e func 5) and #258
(unit 0x0d func 0x0b). Nothing in 17-38 is a SET.

## THERM registrations (unit 0x14)

Each constructor registers a primary SET group and a copy-out of the same
class. Primary = first `_nv017931rm` call [I].

| class | primary surface | size | slots | constructor |
|---|---|---|---|---|
| `0x25` | `0x3c8c0` | `0x220` | `0x20`* | `_nv059442rm` |
| `0x22` | `0x3c4b0` | `0x410` | `0x20` | `_nv059036rm` |
| `0x23` | `0x394b0` | `0x3000` | `0x30` | `_nv058901rm` |
| `0x24` | `0x3cae0` | `0x1250` | `0x90` | `_nv059151rm` |

Copy-outs: `0x41d20/0x410/0x20`, `0x43850/0x210/0x10`,
`0x3dd30/0x3ff0/0x40`, `0x42130/0x1720/0xb0`.

\* Stored slot count for class `0x25` is `0x20`; the constructor passes
`0x10` and `_nv017931rm` raises it to its `0x20` argument (see the
entry-geometry section below). The other rows record the constructor
argument.

The trace's four THERM classes are exactly `0x25,0x22,0x23,0x24`, so
unit `0x14` = THERM is confirmed [T+O]. The primary surfaces are the
`0x39-0x3c` cluster; the `0x3d-0x43` cluster holds the copy-outs.

## CLK registrations (unit 0x0d)

| class | primary surface | size | slots | constructor |
|---|---|---|---|---|
| `0x01` | `0x79d30` | `0x3270` | `0x190` | `_nv020295rm` |
| `0x02` | `0x7f3f0` | `0xaf80` | `0xb0` | `_nv020005rm` |
| `0x03` | `0x79500` | `0x830` | `0x40` | `_nv020139rm` |
| `0x04` | `0x7ebc0` | `0x830` | `0x40` | `_nv020625rm` |
| `0x05` | `0x8a370` | `0x20220` | `0x20` | `_nv020041rm` (variant A) |
| `0x05` | `0x8a370` | `0x10110` | `0x20` | `_nv020035rm` (variant B) |
| `0x06` | `0x7cfa0` | `0x1c20` | `0xe0` | `_nv019994rm` |

Copy-outs: `0x27a0c0/0x430/0x20`, `0x159280/0x1020/0x10`,
`0xaabc0/0x610/0x30`, `0xac840/0xc410/0x620`, `0xb8c50` (two sizes),
plus `0x542000/0x10610/0x830` (a third class-4 registration whose unit/
class byte was not captured).

The trace's classes 1-5 and 6 match the registrations, so unit `0x0d` =
CLK is confirmed [T+O].

### Class 5 size resolved: `0x20220`

`_nv020035rm` (the `0x10110` variant) has **zero relocations and zero
section-relative references** in 580.178.04: it is dead code in this
build. The live constructor is `_nv020041rm` (`0x20220`, slots `0x20`),
called from all three config branches of `_nv020032rm` (`+0x518`,
`+0x516`, `+0x514`). The class-5 group size is therefore `0x20220` for
this driver; variant B should not be used.

## Firmware-side confirmation (2026-12-04)

The PMU ucode (local `pmu_ls.clean`) references every primary surface
in the class map:

| class | surface | ucode site |
|---|---|---|
| THERM `0x25` | `0x3c8c0` | `0x9454` |
| THERM `0x22` | `0x3c4b0` | `0x8eaa` |
| THERM `0x23` | `0x394b0` | `0x8f7f` |
| THERM `0x24` | `0x3cae0` | `0x90a4` |
| CLK 1 | `0x79d30` | `0x26b9b` |
| CLK 2 | `0x7f3f0` | `0x26c71` |
| CLK 3 | `0x79500` | `0x26ae7` |
| CLK 4 | `0x7ebc0` | `0x26a58` |
| CLK 5 | `0x8a370` | `0x26d3a` |
| CLK 6 | `0x7cfa0` | `0x26df1` |

This independently confirms the class/surface map from the firmware
side. The ucode handlers at these addresses are the place to decode the
expected entry layout.

## Recovered RPC builders (2026-12-04)

The non-group THERM/CLK commands are simple parameterized RPCs, not
board-object groups. Builders recovered from the 580.178.04 object:

| builder | unit | func | length | payload |
|---|---|---|---|---|
| `_nv059144rm` | `0x14` | 6 | `0x1c` | u32 at `+0x14` and `+0x18` |
| `_nv016253rm` | `0x14` | `0x0a` | `0x14` | byte at `+0x10` |
| `_nv016256rm` | `0x14` | 4 | `0x14` | byte at `+0x10` |
| `_nv016252rm` | `0x14` | `0x0b` | `0x14` | byte at `+0x10` |
| `_nv059147rm` | `0x14` | 2 | `0x14` | byte at `+0x10` |
| `_nv059365rm` / `_nv059364rm` | `0x14` | 5 | `0x14` | byte at `+0x10` |
| `_nv012583rm` / `_nv020698rm` | `0x0d` | `0x0a` | `0x20` | byte at `+0x10` |

The two CLK func-0xa builders hard-code the byte: `5` in `_nv012583rm`
and `6` in `_nv020698rm`. That matches the trace's two CLK func 0xa
commands (#35/#36) exactly.

The THERM func-6 word is `(*(obj+0x7738) - 1) << 8` when `obj+0x61` is
set and `obj+0x34f` is clear; the client object is not ported yet, so
`pmu_therm_clk` takes it as a parameter. The one-byte THERM values also
come from the client.

Still unlocated: THERM func 3 (#23) and CLK func 0x0b (#258). A
**CLK func 3** builder does exist: `_nv012608rm` at `0x19b57d` emits
unit `0x0d`, func 3, length `0x24`, with payload bytes at `+0x10`/`+0x12`,
u16 `2` at `+0x14`, and a u32 at `+0x18` from the client object. If
#23 is CLK rather than THERM, this is the builder; ask Cool3reeze to
confirm the unit of #23 (0x14 vs 0x0d) and #258 (0x0d vs 0x03). The
`_nv053243rm` func-0xb RPC is unit `0x03`, not CLK.

## Corrected: the raw file is a 0xA00 container, and 'P' pointers remap

The 326.5 KB reference file is not the ROM: it carries an `NVGI` container
header and the image starts at `0xA00`. Its `0x2BE` (`0x9c9e0002`) is
container data, not the BIT 'P' table. The live 512 KiB PROM capture puts
the BIT header at `0x1B0` and 'P' v2 at `0x2BE` (`55 f2 01 00`), and the
descriptor chain (`base=0xE400`, first code-0xE0 image `0x1FC00`) gives
`expansion=0x11800`: pointers above `0xE400` are extended-image offsets
and get `+0x11800`. The remapped slots include `0x20` -> `0x3160E` (VFE),
`0x28` -> `0x3259C` (P[10]), `0x50` -> `0x33040` (P[20]), and `0x48`
-> `0x330F4` (fan management, tag `0x10`). The class-0x25 table `0x12`
is a different, raw pointer: `0x1A5E0` (stock capture), not P slot `0x48`.
`BitPerfTables`/`clk_*` still must not read raw slots as clock tables; the
'P' directory is the power/thermal table set, not the clock programs.
Evidence: `reports/live-vbios-capture-20261204.md`.

## Class-0x25 object and entry geometry (2026-12-04)

`_nv059442rm` (`0xa66f10`) is the class-0x25 constructor. It reads
VBIOS table `0x12` through `dev->0x198` and stores the u32 at
`obj+0x7730` when nonzero; sets `obj+0xa0 = 0x14` (THERM unit) and
`obj+0xa3 = 0`; writes the class byte `0x25` at `container_of(obj)+3`;
and installs six callbacks. It registers two descriptors with
`_nv017931rm`:

| group | descriptor | size | slots | surface | entry |
|---|---|---|---|---|---|
| primary | `obj+0xa8` | `0x220` | `0x20` | `0x3c8c0` | `0x10` |
| copy-out | `obj+0xc0` | `0x410` | `0x20` | `0x41d20` | `0x20` |

The call arguments are `(dev, obj, desc, 0x20, 0x10, 0x220, 0,
0x3c8c0)` and `(dev, obj, desc, 0x10, 0x20, 0x410, 0, 0x41d20)`.
`_nv017931rm` (`0x942860`) writes only the 0x10-byte descriptor:
`[+0]=0`, `[+2]=max(arg4, arg5)`, `[+4]=surface`, `[+8]=size`, and
`obj+0xa2 = arg6`. It writes **no per-slot entries**. The stored slot
count is `0x20` for both groups; the constructor's `0x10` is the lower
argument.

The six callbacks give the entry geometry byte-exactly:

| offset | callback | role |
|---|---|---|
| `+0x8` | `_nv016250rm` | primary filler: `entry[8] = obj[0x7730]` after `_nv017920rm` |
| `+0x58` | `_nv016251rm` | u16 table: `obj + 0xc + 2*i`, max `i = 0x1f` |
| `+0x68` | `_nv016246rm` | source records: `obj + 8 + 0x18*i` |
| `+0xf0` | `_nv016243rm` | copy-out filler: `entry[0xc] = obj[0x7730]`, `entry[0x10] = obj[0x7734]`; gated on `dev->0x2120` and byte `+0x97b` |
| `+0x118` | `_nv016244rm` | primary pointer map: `base + 0x20 + i*0x10` |
| `+0x120` | `_nv016245rm` | copy-out pointer map: `base + 0x10 + i*0x20` |

So the primary group is a `0x20`-byte header plus `0x20` entries of
`0x10` bytes (`0x220` total); the copy-out is a `0x10`-byte header plus
`0x20` entries of `0x20` bytes (`0x410` total). Both sums match the
registered sizes exactly.

The class-0x25 object's source is a **0x60-byte record** built by
`_nv059116rm` (`0xa8d020`) with `[0] = 2` and `[0x58] = 0`, passed to
`_nv059439rm`; on success the driver sets bit 0 of `obj+0x7734`.
`_nv012207rm` (`0x941c80`) builds only the 0x14-byte group header from
`obj+0xa0` (unit), `obj+0xa2` (request byte) and the class byte at
`object+3`; neither it nor the constructor copies the 0x60-byte record
into entries.

Still open: the remaining primary-entry fields (`+0..+7`, `+0xc`) and
the `0x18`-byte source records; those are the next decode.

## Missing payloads

The trace gives the class IDs but not the bytes for:

- unit `0x14` funcs 6, 3, `0x0a`, 4;
- unit `0x0d` funcs `0x0a` (two) and `0x0b` (#258);
- the group SET entries for every class above (class `0x25` now has a
  decoded layout; its remaining entry fields are still unknown).

Only the group SET surfaces/classes and the class-0x25 geometry are
known. Posting empty headers is not the stock shape; the PMU may accept
the header but the SET handler will not find the objects it needs.

## Consequence

Implement the confirmed THERM groups first (classes 0x25,0x22,0x23,0x24
with the primary surfaces) behind a default-off switch. CLK classes 1-4
and 6 are usable if their entries can be built; class 5 uses `0x20220`. No hardware until the off-line headers are validated against
the VBIOS tables and the user approves a window.

## 2026-12-04 disassembly confirmation (class 0x25)

`objdump` on the unstripped object confirms the constructor and callbacks:

- `_nv059442rm` (`0xa66f10`): calls the VBIOS table reader with `edx=0x12`
  through `[dev+0x198]`, takes the returned u32 at `[rbp+0x14]`, and stores it
  at `[obj+0x7730]` when nonzero. It sets `obj+0xa0 = 0x14` (THERM), the class
  byte `[container+3] = 0x25`, and registers the two descriptors
  (`0x20/0x10/0x220/0x3c8c0` and `0x10/0x20/0x410/0x41d20`).
- `_nv016246rm` (`0xa66a40`): source-record getter, returns
  `obj + 8 + 0x18*idx` (`lea rax,[rdx+rdx*2]; lea rax,[rdi+rax*8+0x8]`).
- `_nv016250rm` (`0xa66a80`): primary filler, `entry[8] = obj[0x7730]` after
  `_nv017920rm`.
- `_nv016243rm` (`0xa66af0`): copy-out filler, `entry[0xc] = obj[0x7730]`,
  `entry[0x10] = obj[0x7734]`, gated on `dev+0x2120` byte `+0x97b`.
- `_nv059439rm` (`0xa672c0`): copies a 0x60-byte source record and calls the
  group constructor; the 0x18-byte source-record fields remain the open decode.

The earlier "packed" reading was the container header at raw `0x2BE`;
the live image's 'P' table is at image `0x2BE`. P slot `0x48` is the
fan-management table (`0x330F4`), **not** the class-0x25 table. The
stock INIT capture shows the class-0x25 group is a single-entry header
(`0x0025FF01`, count 1) whose `+0x0C` field is the raw VBIOS
reader-ID-0x12 pointer `0x1A5E0`; the 0x220 primary and 0x410 copy-out
are otherwise zero. `gv100_pmu_tables::CLASS25_*` / `emit_class25` hold
the captured bytes. The remaining blocker for the INIT client loop is
the group's request/client callback, not the class-0x25 bytes.

## Client node dependencies (2026-12-04)

The class constructors do not post straight to the PMU: they register nodes
in the INIT dependency graph (`_nv052999rm`), keyed by a 64-bit command
bitmap. The class-0x25 primary waits on `{3, 34}`; its callback
(`_nv016254rm`) runs the clock method `[clock+0x2f8]` and then marks command
`35`, which releases the class-0x25 copy-out. The class-0x24 node waits on
`{21, 35}`. See `init-client-loop.md` for the helper identities and the exact
completion rule.

## 2026-12-06: client callback and group post path

`therm-client-callback-20261206.md` decodes `_nv059142rm` and the two node
callbacks. The group posts are descriptor-driven: `_nv017916rm` installs
`_nv017944rm` (`+0x100`, primary) and `_nv017936rm` (`+0x108`, copy) on the
group object; both call `_nv012207rm`, which flushes the surface, submits the
0x14-byte request (`[0x10]` = class, `[0x11]` = copy flag) and flushes the
copy-out when the flag is set. The trace's late class-5/class-0x23 posts are
those copy instances; the class-0x25 copy node only posts THERM func 0x0b
(gated off in the trace). `_nv059214rm`'s class-0x24 node has an optional
bit 9 (`client+0x7325`) and an alternate `{15}` mask (`pmu+0x80b`);
`_nv016309rm` posts THERM func 2 when `pmu+0x981` and stores the flag at
`client+0x7326`.
