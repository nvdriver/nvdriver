# GM204 KEYS REA — NVIDIA 580.178.04 (`nv-kernel.o_binary`)

> **Chip-attribution correction (2026-12-19, handoff 1797625535):** this REA was run
> against the HAL `0x19` branches, which are **GM108**, not GM204 — `4c470005 = 0x19`
> was the 25-record pack count; the 970's chip word is `0x1b` (`4c470001`). The
> not-found verdict below therefore describes GM108's KEYS surface. The
> accessor-dead-code finding and the runtime-topology derivation (`_nv033147rm`)
> are chip-independent observations likely to hold for `0x1b` as well, but the
> `0x1b` setters must be re-traced before any GM204 KEYS claim is made (R2 of the
> corrected plan).

**Task (as originally scoped, on the 0x19 = GM108 branches):** extract the stock values the 580
driver programs for HAL chip word `0x19` into the
GPU object's `+0x420` KEYS table — keys `0x17` (tpc_per_gpc), `0x1c` (pes_per_gpc), `0x1e`
(tpc_per_pes_limit) — plus any chip-dependent golden-geometry defaults (stock counterpart of
`Sizes::gm200_defaults`).

**Verdict: NOT FOUND — and provably absent as static per-chip data (on the 0x19 paths).** In
580.178.04 the KEYS table
is runtime storage on the per-GPU object. The only code that ever *writes a value* into it is dead
code in this build; the only other writes are zero-initialization; and the GR floorsweep topology
that our `Sizes::gm200_defaults` models is derived from **live registers at runtime**, not from
static per-chip keys. No static per-chip golden geometry was found on these paths.

All addresses below are `.text` VMAs (== file offsets in the object). Disassembly cache:
`/tmp/opencode/nvk-full.asm`; raw checks against `nvextract/kernel/nvidia/nv-kernel.o_binary` with
`objdump -d --start-address=…` and raw `.rela` parsing (relocations print under the *following*
instruction in the cache — addends were re-verified from raw `.rela.text` where it mattered).

---

## 1. The KEYS table — layout proven from the accessors

Byte-indexed array at `HalObj + 0x420 + 32*impl + key`, `impl ∈ 0..5` selected per device family.

**Setter — `_nv044229rm` @ `0x4bab70`** (the only value-writer in the entire binary):
```
4bab93:  mov %bl,0x420(%rax,%r12,1)      ; rax = 32*impl, r12 = HalObj base
```

**Getter — `_nv045357rm` @ `0x4babb0`**:
```
         call _nv043032rm                ; resolve impl
         shl $0x5,%rax                   ; *32
         movzbl 0x420(%rax,%rbx,1),%eax  ; read key byte
```

**Impl resolver — `_nv043032rm` @ `0x90c3e0` (0xaa bytes, verified against raw objdump):**
```
90c407:  movzbl 0x3d(%rax),%eax          ; device family byte (via _nv053303rm chain)
90c413:  lea (%rax,%rax,2),%rax          ; *3
90c417:  movzbl 0x2d7(%rbx,%rax,8),%eax  ; impl = *(HalObj + 0x2d7 + 24*family)
90c41f:  cmp $0xff,%al / je → mov $0x5   ; 0xff ⇒ default impl 5
90c425:  cmp $0x5,%al / ja → dbgprint 0x1118 / 0x110b, return 5
```
The `0x2d7(%rbx,%rax,8)` access carries **no relocation** (raw `.rela.text`: last reloc before it
is `0x90c3fe R_X86_64_PC32 _nv053303rm-0x4`, next is `0x90c44d _nv047869rm-0x4`) — pure
object-internal addressing; there is no static instance behind it.

**HalObj identity — `_nv020153rm` @ `0x20cd80`** (per-GPU construction):
```
20e239:  lea 0x110(%r14),%rax            ; HalObj = pGpu + 0x110 (self-pointer)
20e2a1:  mov %rax,0x2250(%rbx)
20e2b0:  mov %rax,0x22c8(%rbx)           ; *(pGpu+0x22c8) = HalObj
```
⇒ keys effectively live at **`pGpu + 0x530 + 32*impl + key`**; the impl-select table at
`HalObj+0x2d7..+0x367` = `pGpu+0x3e7..0x477`.

**Other accessors (all consistent):**
- `_nv044738rm` @ `0x484e20` — dword key `0xc` (`0x42c`).
- `_nv044232rm` @ `0x4842c0` — runtime reader: `4844a1: movzbl 0x420(%rax,%rbx,1),%eax`
  (`rax = 32*impl`, `rbx` = engine object from `_nv029329rm(*(pGpu+0x450), 0x10f)`).
- `_nv014105rm` @ `0x4b8830` — reads key `0` + dword `0xc` into a context (`4b8976`, `4b8988`).

**Init-time zeroing — `_nv044233rm` @ `0x484a90`** (per engine during GPU init):
```
484c09:  movl $0x0,0x42c(%rdx,%rsi,1)    ; dword key 0xc = 0 (guard: bit 0x40 of [rcx+7])
484c22:  movb $0x0,0x420(%rax,%rsi,1)    ; key 0 = 0 (guard: bit 0x10 of [rcx+9])
```

---

## 2. What the chip-0x19 paths actually do

### 2.1 `_nv006035rm` @ `0xc89b50` — HAL vtable installer
Writes ~40 function pointers at `+0x2a0..+0x420` of its object. Its per-chip dispatch:
- GM200/GM206/GP100 branch @ `c8a46e` → installs `_nv052096rm` (returns `.rodata+0x26130`) into slot `+0x318`.
- **GM204 branch @ `c8ab08`** (fall-through once the earlier chip tests fail, i.e. the remaining
  Maxwell2 chip word 0x19) → installs `.text+0xc88e80` = `_nv052093rm`, a stub:
  `xor %eax,%eax; ret`, into slot `+0x318`; tail @ `c89f1f` continues with `+0x31c = _nv052097rm` etc.
- Tail block `c8a6be..c8a6f5` installs slots `+0x400..+0x420` = `_nv010017/19/16/21/18/20rm` — six
  tiny forwarders (`lea 0x108(%rsi),%r8; mov 0x138..0x160(%rsi),%rax; jmp *%rax`).

**No key writes anywhere in the GM204 branch.** For chip 0x19 the driver installs a *stub* where
GM200/GM206/GP100 get a descriptor.

### 2.2 `_nv005852rm` @ `0xc8bc20` / `_nv005834rm` @ `0xb9be10` — per-chip flag writers (NOT keys)
Both read a 16-bit chip word at `info+0x10`, classify by `word >> 5` (0x19 ⇒ class 0), and gate the
Maxwell2 family with `mov $0xff000000; bt %rcx,…` (chips 0x18–0x1f). For chip 0x19 they write
single-byte flags at `+0x42b=1, +0x438=0, +0x439=(0x78000>>0x19)&1=0, +0x43a=0, +0x43b=1,
+0x43c/d/e=0 (word), +0x443=0, +0x445=1` (plus `+0x62c=0, +0x630=0`). These are feature flags of a
different structure — the `+0x62c/+0x630` writes rule out the keys-row base (keys rows are 32 B).
Not the KEYS table; included only because their `+0x42x` displacements superficially resemble it.

### 2.3 GR topology — runtime, not static
The floorsweep topology the driver actually uses is computed from live registers:
- `_nv033147rm` @ `0x661d90` builds per-GPC 48-byte records at `grObj+0x570` from live PES masks
  (reads PTOP-style regs at `+0x2270/0x2278/0x2280/0x2288` of its input object):
  `+0x20/4*ppc` = TPC mask per PES, `+0x30/4*ppc` = union mask, `+0x0c(+4*ppc)`-ish count fields.
- `_nv032996rm` @ `0x63bbc0` = PES count per (gpc,ppc) (`grObj+0x570 + 480*gpc + 4*ppc` window).
- `_nv032999rm`/`_nv032936rm` @ `0x63bd30`/`0x63bc70` = TPC / union mask getters.
- `_nv033148rm` @ `0x64dce0`, `_nv033149rm` @ `0x662780` = "GPC has max TPCs" / "PES with TPCs"
  scans, writing `grObj+0x5ec` flags with `0x600(%rax)&3` / `(>>2)&3` class tests.

There is no static per-chip golden geometry consumed on this path — hardware topology is read from
registers every time.

---

## 3. Exhaustive negative searches (do not repeat)

1. **Sole value-writer is dead code.** `grep` of every `mov` form in `.text`: the only store of a
   *value* into the keys array is `_nv044229rm` @ `4bab93`. Its only caller `_nv013129rm`
   @ `0x32d760` has **zero relocations** in `.rela.text`, `.rela.data`, and `.rela.rodata` — the
   whole accessor family (`_nv044229rm`, `_nv045357rm`, `_nv044232rm`, `_nv044233rm`,
   `_nv044738rm`, `_nv045691rm`, `_nv014105rm`) is unreferenced except from each other. It is a
   vestigial RM debug/API surface in this build.
2. **All stores into the keys windows are known.** Whole-file perl scan over all `mov[lwqb]`
   forms: non-immediate stores with displacement `0x420..0x45f` (747 hits, `keysets-all.txt`),
   all register stores into `[reg+0x530..0x5a0)` (pGpu window; 5 SIB hits), all SIB stores with
   displacement `0x400..0x47f` (≈15 hits) — every hit is either the accessor/zeroing above or an
   unrelated object (checked enclosing functions: `_nv012986rm` `0xf5a94`, `_nv042715rm`
   `0x18076e`, `_nv013039rm` `0x298f0f`, `_nv018154rm` `0x2d99ca`, `_nv042634rm` `0xad4cd6`,
   `_nv049079rm` `0x7e696`). **No `movb $imm` initializes any key byte anywhere.**
3. **No memcpy/lea fill.** All 361 `lea 0x5xx(%rXX)` sites spot-checked — none feed a copy into
   the keys window.
4. **No static blob in .rodata/.data.** The `.rodata` descriptor sets around the HalObj installer
   `_nv020152rm` @ `0x1ffcb0` are pure pointer tables:
   `_nv021339rm` @ `0x4c46040` = `[self, _nv021087rm, _nv020588rm, _nv020594rm, _nv021054rm,
   _nv020121rm, _nv020877rm, _nv019885rm]`; `_nv021354rm` @ `0x4c46080` = `[self, _nv021087rm,
   _nv020588rm, _nv020594rm, _nv021062rm, NULL, NULL, NULL]`; third set @ `0x4c460c0` =
   `[_nv021341rm, _nv021090rm, _nv020591rm, _nv020596rm, …]`. `_nv020877rm` is a 0x3e0-byte
   *function* (`0x1dd060..0x1dd440`), not a data blob. `.rela.data`/`.rela.rodata` contain **no**
   references to any key accessor.
5. **Residual unknown:** if the closed-source portions of the driver populate keys at runtime
   through an exported interface, those values still do not exist in `nv-kernel.o_binary` — the
   object contains no key-value constants for them to copy.

---

## 4. Per-key status for chip word 0x19 (GM204)

| Key | Meaning (our tree)        | Stock value in 580.178.04 | Status |
|-----|---------------------------|---------------------------|--------|
| 0x17| tpc_per_gpc               | —                         | **NOT FOUND (unverified)** |
| 0x1c| pes_per_gpc               | —                         | **NOT FOUND (unverified)** |
| 0x1e| tpc_per_pes_limit         | —                         | **NOT FOUND (unverified)** |
| 0x0 | (context key)             | 0                         | zeroed at init, `_nv044233rm` `484c22` |
| 0xc | (dword context key)       | 0                         | zeroed at init, `_nv044233rm` `484c09` |

Golden-geometry defaults for GM204: **NOT FOUND** — the 580 driver computes GR floorsweep
topology from live registers (`_nv033147rm` and friends, §2.3), so the stock counterpart of
`Sizes::gm200_defaults` does not exist as static data in this binary.

**Consequences for our tree:**
- The litter values in `src/nvidia/src/gpu/golden_run_gm200.rs`
  (`tpc_per_gpc = 4, pes_per_gpc = 2, tpc_per_pes_limit = 2`) remain **guesses** — they are not
  backed by 580.178.04 for GM200 *or* GM204. This REA upgrades that note from "not found for
  GM200" to "provably absent for all chips".
- No contradiction with GM204 hardware reality (4 GPC / 13 TPC / 8 PES) can be assessed — there
  are no stock values to compare against. The runtime-derived GR records (`grObj+0x570`,
  §2.3) are the driver's actual source of truth; reproducing that mechanism (not a key table)
  is the faithful clean-room path.
