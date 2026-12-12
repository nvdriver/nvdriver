# GM107 Virtual P-state 1.0: header bytes are row indexes, and which byte feeds which vP-state

Date: 2026-12-12  
Evidence types: `[D]` static REA of NVIDIA Linux driver 580.178.04; `[O]` offline reading of VBIOS images (no hardware run). Anything not read in the binary is marked "not verified".

This extends `byte16-to-0x400.md`. That report left open how stock resolves a nonzero header byte; this one reads the lookup (`_nv013015rm`) and the parser fields it compares, and lifts the "key 0 only" limit of that report.

## Input and reproducibility

- Package `NVIDIA-Linux-x86_64-580.178.04-no-compat32.run`, SHA-256 `1833c8c5c53481dfab46df442c3de26ec5d4c35084e03d94ad93746d29899750`.
- `kernel/nvidia/nv-kernel.o_binary`, SHA-256 `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b` (112,677,456 bytes). Same object as the previous report.
- Ghidra 12.2, no auto-analysis; each function bounded by its ELF symbol size. `.text` file offset is `0x40`; Ghidra's loaded address is `0x0616f810 + st_value`.
- Ghidra shows every indirect call as `CALL 0x06fefa20`. The ELF `.rela.text` entry at each of those sites is `__x86_indirect_thunk_rax`: they are calls through function pointers. Every call and data reference below was taken from the relocation table, not from Ghidra's target.
- Raw-byte claims: `bayt-kanitli-re/scripts/verify_claims.py` against the pinned object digest passes the SHA-256 and 9 of 9 claims, at file offsets `0x27d384`, `0x27d399`, `0x282001`, `0x282016`, `0x282036`, `0x282073`, `0x282328`, `0x85f362` and `0x85f840`. The remaining statements are readings of the disassembly and are not covered by the verifier.

## 1. The key is the row index

Symbols (`st_value`, size): `_nv000272rm` (`0x281da0`, `0xc77`), `_nv013015rm` (`0x27d300`, `0xc1`), `_nv051079rm` (`0x891a50`), `_nv051060rm` (`0x891cc0`), `_nv012206rm` (`0x93d1a0`, `0x260`), `_nv018065rm` (`0x93d400`).

- `_nv051079rm` allocates a container, stores it at `gpu_state+0x1ff8`, and calls `_nv000272rm` (the Table 1.0 parser) on it. The container holds an array of up to 255 object pointers (`+0x08`), a capacity (`+0x18`), an iterate callback (`+0x40` = `_nv012206rm`), an add callback (`+0x30` = `_nv018065rm`), and 28 slot bytes at `+0x888..+0x8a3`, initialised to `0xff`.
- For each table row `_nv000272rm` builds a descriptor. The descriptor byte at `desc+0x90` is the parser's **row counter**, not a byte read from the row (`0x282016`: `88 9d 48 01 00 00`). The counter is incremented for every row, including skipped ones (`0x282073`: `83 c3 01`). `_nv051060rm` copies `desc+0x90` into the new object's `+0x90`.
- A row becomes an object only if its byte 0 (`e0`) is in `1..0xf` (`0x282036`), and the P-state list holds at most 9 entries. Registered objects are placed in the container array in registration order (`0x282328` reads the registration counter `[RBP+0x33]`).
- `_nv013015rm(gpu_state, selector)` iterates the container with `_nv012206rm` and returns the array index of the first object whose byte at `+0x90` equals the selector (`0x27d399`: `0f b6 80 90 00 00 00 44 39 e0 74 2b`). `0xff` or no match returns `0xffffffff`. The caller stores the low byte at `container+0x888+slot` (`_nv061037rm`).

**Result `[D]`:** a header byte `K` selects table row `K` (0-based, counting skipped rows). The byte stored in the slot is the object's registration ordinal, which equals `K` only when no earlier row was skipped. Row `K` is usable if `K < row count` and its `e0` is in `1..0xf`. The earlier "key 0 only" limit can be read as this rule.

## 2. Header byte to vP-state

`_nv000272rm` calls `_nv013015rm` and `_nv061037rm` once per header byte (header size `0x17`, format `23b`, one dword per byte):

| header byte | slot | vP-state read from this slot |
|---|---|---|
| 15 | `0x11` | `0x200` |
| 16 | `0x12` | `0x400` |
| 17 | `0x10` | `0x800` |

For bytes 6..14 and 18..22 the slots are `0x00..0x08` and `0x09..0x0d` (full list in the disassembly). `_nv058431rm` (`0x85f2c0`) maps the requested state to a slot: `0x800` branches to the slot-`0x10` block (`0x85f362`: `3d 00 08 00 00 0f 84 d3 04 00 00`, then `0x85f840`: `ba 10 00 00 00`). `_nv051077rm` returns the slot byte; `_nv058431rm` accepts it only if it is below the container capacity and the object exists, otherwise it ends with status `0x56`.

## 3. Row layout from the header

Row stride is `k2 + k3*k4` (header bytes 2, 3, 4): entry size, sub-entry size, sub-entry count. Row `i` starts at `table + header_size + i*stride`. Row byte 0 is `e0`; bytes 1..4 are two u16 fields; each sub-entry is one u16, stored multiplied by 1000 in the descriptor. For `k2=5, k3=2, k4=1` this is a 7-byte row whose u16 at row offset 5 is the clock. The `& 0x3fff` mask used by `nvml_ctrl.rs` does not appear in this parser; it does not change any value seen on the images below (`0x070b`, `0x0879`, `0x07f7`, `0x010e`).

## 4. What this gives for the images published so far `[D]` + `[O]`

- **GTX 750 Ti** (`10de:1380`, ROM SHA-256 `6c9672475620452426d2bc538cc5a05cec39eb0e52b5e28bc0a7dd87d9ee1733`, as published on #1337): header bytes 15/16/17 = `02 00 01`, rows 0..2 start with `0f`, rows 3..29 with `0xff`. So `0x200` → row 2, `0x400` → row 0, `0x800` → row 1; no earlier row is skipped, so ordinal equals row index.
- **GTX 850M** (`10de:1391`, VBIOS 82.07.47.00.05, 102,912-byte ROM, SHA-256 `ec63acf8bd50fe84c4058e1c0fad172d0eb8ec984a3c2cf12bfe6a7dd6fd39e1`): bytes 15/16/17 = `00 00 00`; rows 0 and 1 start with `0f` (clock fields 1803 and 270), rows 2..40 with `0xff`. All three states → row 0.
- On both images, bytes 15 and 17 select rows that carry the same clock (750 Ti: rows 2 and 1, both 2039; 850M: both row 0), so the clock values cannot tell the two bytes apart. They do select different virtual states (`0x200` and `0x800`). No stock capture of `0x800` exists for either board, so what stock returns for `0x800` remains open.

## Not established

1. How `_nv050458rm` / `_nv050414rm` turn the selected object into the reply clock. Row selection is proven; that the reply for `0x800` equals the row's sub-entry clock is not.
2. `_nv054325rm` and the flag at `gpu+0x970`: rows 0 and 1 may have their `+0x94/+0x98` fields replaced when they are set.
3. Other creators of type-2 objects (`_nv013054rm`, `_nv013055rm`, `_nv014886rm`, `_nv015146rm`, `_nv015092rm`) were not analysed for GM107.
4. `nvml_ctrl.rs` rejects only a row whose byte 0 is `0xff`; stock also skips `e0 == 0` and `e0 > 0xf` rows. Not changed here.

No code or hardware was touched for this report.
