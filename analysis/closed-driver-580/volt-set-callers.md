# VOLT SET / SANITY callers and payload (580.178.04)

Disassembly of the unstripped original object
(`/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary`, nm addresses) on
2026-12-03/04, plus the VFIO trace facts from issue #136 comment
`7390853459`.

## Correction: the path is live

The earlier "SET is dead code" note counted only relocations that name the
symbol. The reference is section-relative: at file offset `0x8ac84f`,
`_nv050320rm` (`0x8ac810`) stores `_nv014814rm` (`0x8ac780`) into
`obj+0x460` with `R_X86_64_32S .text+0x8ac780`. So `_nv014814rm` is a
callback, not dead code.

```
_nv050320rm (0x8ac810)                 ; creates a 0x470-byte object, type byte 4
  obj+0x460 = _nv014814rm              ; R_X86_64_32S at 0x8ac84f
_nv014814rm (0x8ac780)
  -> _nv050311rm (0x85ac90) case 9     ; 0x85aea8
       -> _nv060974rm (0x9c5f20)       ; func 2 SET
```

`_nv050320rm` is called from `_nv050321rm` at `0x856a4a`.

## The two builders are siblings

`_nv060974rm` (func 2) and `_nv060973rm` (func 5) have the same shape:

```
args: rdi=rm, rsi=pmu, edx=client, rcx=input

guards: *(rm+0x2120) != 0
        rm_obj+0x9b7 != 0                 ; PMU/firmware state
        *(pmu+0x152) != 0                 ; OBJVOLT object constructed
        rm_obj+0x9b6 != 0                 ; func 2 only
zero frame:  0xdc bytes at rbp
eax = input[0]
rpc[0x10] = client
copy 0xC0 bytes from input+4 to rpc+0x18
rpc[0x14] = input[0]
rpc[0..2] = 0x0e00                        ; unit 0x0e
rpc[2] = 2 (or 5)
post: _nv052461rm(rm, *(pmu_obj+0xf68), rpc, 0xd8, 0, 0, 1)
```

| rpc offset | value |
|---|---|
| `+0x00` | `0x00` |
| `+0x01` | `0x0e` (unit VOLT) |
| `+0x02` | `0x02` (SET) / `0x05` (SANITY) |
| `+0x10` | client id (byte) |
| `+0x14` | `input[0]` (u32) |
| `+0x18..0xd8` | verbatim 0xC0-byte caller struct |

## What stock sends (VFIO trace, #259)

- `+0x10 = 1` (client, `VOLT_CLIENT_PERF_CORE_VF_SEQ`)
- `+0x14 = 1` (`input[0]`)
- `+0x1c = 737500` (uV; the struct's second dword)
- no other non-zero field reported.

So the 0xC0 struct for client 1 is zero except `struct[1]` at `+0x1c`.
The previous local builder wrote the uV twice (`+0x1c` and `+0x20`); the
second copy is removed in `pmu_volt::init_volt_set_voltage_rpc` and pinned
by a byte-exact test. `+0x18` stays 0 (`rail_idx = 0`).

`_nv060973rm` is called from `_nv050280rm` at `0x8953d2` with the same
client (`edx=1`) and the cached request at `obj+0x154c`; the same function
calls the SET builder with that request. The cached request is filled by
`_nv021137rm` (`0x189c20`) from the VFE/clock tables, which is why its
`+0x08` dword is a voltage and not a caller constant.

## Second caller

`_nv014808rm` (`0x894980`):

```
if (*(u16*)(rsi+0x358) == 0) return 0x56
if (*(u8*)(rdx+0x1613) != cl) return 0
rsi = *(rdi+0x20e0)                       ; PMU object
rcx = rdx+0x154c                          ; cached 0xC4 request
edx = 1
_nv060974rm(...)
_nv052695rm(rdx+0x194, rdx+0x154c, 0xc4, 0xc4)   ; cache the accepted request
```

This is the cached-request path, not a userspace control.

## Dispatcher `_nv050311rm` case map

`eax = *(u32*)r8`; guards on `rm+0x917/0x918/0x926`.

| case | target | notes |
|---|---|---|
| 1 | `0x85ae00` | `_nv050306rm` / `_nv020699rm`, index from `r8+0x1c` |
| 3 | `0x85af00` | |
| 5 | `0x85acff` | `rm+0x1ec0`, indirect via `+0x790` |
| 7 | `0x85b010` | |
| 9 | `0x85aea8` | `_nv060974rm(rm, *(rm+0x20e0), 1, r8+0x1c)` |
| 0xa | `0x85add2` | `rm+0x22c8` |

Case 9 is the only SET producer in this dispatcher. `r8+0x1c` is the
control input struct (`input[0]` = 1, uV at `input+8`).

## Open points

1. The callback object: `_nv050320rm` installs `_nv014814rm` at
   `obj+0x460`, but `_nv050291rm` enables bits 8/9 of `*(obj+0x881b8)`
   and invokes `+0x350`, a different callback. Both live in the same
   0x470-byte object; the relationship and the `+0x460` invoker are open.
2. Whether the remaining 0xB8 bytes of the 0xC0 struct are truly zero on
   stock. The trace lists only `+0x10`, `+0x14`, `+0x1c`; ask for a raw
   #259 dump if any doubt remains.
3. What stock does between command #39 and #257 (the late-SET gap).
   Cool3reeze has been asked for the unit `0x0e/0x0d/0x14` commands in
   that range.

## Consequence

Do not send SET on silicon yet. The payload is now byte-matched to the
trace, but window15 sent it ~230 commands too early. Implement the
THERM/CLK prefix and the func-5 sanity first; then one SET at the end of
the sequence in an approved window.
