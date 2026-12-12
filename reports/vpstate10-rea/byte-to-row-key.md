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

## 5. Where the reply clock comes from (`_nv058431rm`, `0x400` and `0x800`) `[D]`

After the slot byte is resolved (section 2), `_nv058431rm` takes the object at that ordinal and produces the reply in three stages:

1. **Stage A**, `_nv050458rm` -> `_nv050425rm`: every reply entry gets the clock of the object's **P-state** (`obj+0x9c` selects the P-state) from the P-state's own clock table.
2. **Stage B1**, `_nv015114rm` (object method at `obj+0x40`) -> `_nv051007rm`: the same P-state table again, for each domain in the domain list.
3. **Stage B2**, `_nv015114rm`: for domain-table index `j = 1` it calls the object method `_nv015117rm` (`obj+0x20`), which returns `*(u32 *)(obj + 0x9c + j*4)`, i.e. **`obj+0xa0`**, and writes it into every reply entry whose id equals that domain's id (`gpu+0x1bc4 + j*0x168`).

`obj+0xa0` is the parser's sub-entry 0 clock, the row's u16 stored multiplied by 1000 (section 3). It is the only object field that becomes a reply clock; `obj+0x94/+0x98` (row `e1`/`e2`) are not read anywhere on this path. The domain table is built by `_nv050980rm` and has at most two class-2 entries (domain class `flags & 3 == 2`), so the loop runs for `j = 1` only: **one domain, the first class-2 domain, gets the row's clock; every other domain keeps its P-state-table value.**

- `0x400` and `0x800` use the same function and the same object methods. They differ only in which object the slot names. `_nv051079rm` additionally clamps and quantises the clock of the **slot-`0x10` object** (`0x800`) at init through `_nv050414rm`; the other objects keep the raw `u16 * 1000`. Whether that adjustment changes any value on a real table is not verified.
- On the GTX 850M all three states name row 0, so the observed `0x400` reply of 1,803,000 kHz is the row's `1803 * 1000`. The first class-2 domain's ID and the init-clamp result are resolved in section 6; its GPC/GPC2CLK name remains unverified.
- `_nv054325rm` is a predicate on the chip identity pair (`id 0x1b` -> `(0x120, 4)`, a GM204-class check). Its only direct caller is `_nv000272rm`; it gates the `gpu+0x970` test and the `_nv050622rm` rewrite of `obj+0x94/+0x98`. For a chip other than `(0x120, 4)` the gate is false. That GM107 is such a chip is an assumption, not read from a name table. Because `obj+0x94/+0x98` do not reach the reply clock, it would not change the result either way.
- `_nv051069rm` chooses the container source: with `byte [gpu+0x357]` non-zero it runs `_nv051079rm` (the Table 1.0 parser path above); with zero it runs `_nv051081rm`, which feeds `_nv013054rm` and `_nv013055rm` instead. Those two do not add objects to the container built by `_nv051079rm`. `_nv014886rm`, `_nv015146rm` and `_nv015092rm` also create objects of descriptor type 2; they are registered only for other chips (see "Closed" below), so they cannot add to the GM107 container.

Verified bytes for this section (`verify_claims.py`, 14 of 14 and the SHA-256) at file offsets `0xddc0`, `0x5d2c50`, `0x5d2c09`, `0x282023`, `0x28202c`, `0x28245c`, `0x891b6b`, `0x8918c5`, `0x89186a`, `0x891699`, `0x891623`, `0x85f603`, `0x85f66e` and `0x8916e2`. The rest of this section is a reading of disassembly and relocations, not covered by the verifier.

## Closed, corrected, still open

**Closed `[D]`:** GM107 is chip id `0x18` -> `(0x110, 7)` (`_nv031281rm`); on it `gpu+0x357 = 1` and `gpu+0x358 = 0` (`_nv005850rm`), so `_nv050980rm` takes path 1 and the Table 1.0 parser path is selected. `_nv050696rm`, `_nv050697rm` and `_nv050702rm` are registered (in `_nv006027rm`) only for other chips (family 1 impl 13/14, family 2 impl 5..9, family 0 impl 0x1f), so `_nv014886rm`, `_nv015146rm` and `_nv015092rm` cannot add objects to the GM107 container.

**Correction:** the domain-table selector in `_nv050980rm` is the class field (`domain+0x38`, from the table entry's `flags & 3`), not the type field (`domain+0x34`); "type-2" in earlier drafts meant class 2.

**Resolved in section 6:** the first class-2 domain entry is type `0x0d`, ID `0x1000`; on the 850M, 1,803,000 kHz remains unchanged through the init clamp and quantiser for every table key present in that ROM. The domain's GPC/GPC2CLK name is still not established.

Also not changed here: `nvml_ctrl.rs` rejects only a row whose byte 0 is `0xff`; stock also skips `e0 == 0` and `e0 > 0xf` rows.

## 6. VBIOS tables behind the class-2 domain and the 850M init clamp `[D]`

This section extends the static REA with NVIDIA Linux 580.178.04 `nv-kernel.o_binary` (SHA-256 `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`) and the GTX 850M ROM (SHA-256 `ec63acf8bd50fe84c4058e1c0fad172d0eb8ec984a3c2cf12bfe6a7dd6fd39e1`). The accompanying byte verifier reports 37/37 binary claims and 22/22 ROM claims OK; decompile/control-flow, relocation, table transcription and manual arithmetic statements are separate readings and are not all covered by those claims.

- **Writer correction.** `_nv013040rm` writes the candidate `+0x3b4` values into a temporary 0x680-byte performance entry, not the VBIOS object. The BIT `P` token v2 parser `_nv037435rm` writes P-data dword 0 to `vbios+0x3b4` and P-data dword 12 to `vbios+0x404`. In this single-image 850M ROM, those tables start at image offsets `0x74bb` and `0x7604`; the related quantiser table at `vbios+0x408` starts at `0x766a`.
- **First class-2 domain.** The 850M domain table at `0x74bb` has its first class-2 entry at `0x75ec`, bytes `00 0a 00 00`. The decoded type is `0x0d`, and `_nv021164rm` maps its type bit to domain ID `0x1000`. This establishes the entry's type and ID, not its public name. No driver-internal evidence found in this REA names ID `0x1000` as GPC/GPC2CLK; that label remains an external assumption `[A]`.
- **850M init clamp.** `_nv000243rm` reads the step table at `0x7604`; its class-2 type-`0x0d` ranges have low 270 MHz and highs 810 MHz or 2,169 MHz, keyed by the slot-`0x10` P-state order byte. The quantiser table at `0x766a` comes from VBIOS and populates `gpu+0x1ba8`. For the three order keys present in the 850M tables, input 1,803,000 kHz remains 1,803,000 kHz through the clamp/quantiser path (including the cap-and-add branch). This is a static result for the 850M table, not a direct `0x2080a026` capture.
- **750 Ti limits.** The 750 Ti ROM was not available to this REA. For 2,039,000 and 2,169,000 kHz the report establishes conditions under which those inputs would remain unchanged; it does not establish its step/quantiser tables or the clamp result on that board.
- **Still open.** The slot-`0x10` P-state order byte at `pstate_entry+0x30`; full decoding of `_nv058542rm`, `_nv051013rm` and `_nv050523rm`; byte-level confirmation of the `_nv020154rm` stub assignment to `gpu+0x140`; and the GPC/GPC2CLK name. These do not change the 850M 1,803,000 kHz result above. The 750 Ti outcomes require its ROM or an equivalent direct observation.

No code or hardware was touched for this report; the added evidence is static REA plus offline ROM decoding only.
