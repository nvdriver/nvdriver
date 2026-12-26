# up1009: REA of stock 580.178.04 nvkms — dither, OLUT, cursor-disabled

Binary: `nv-modeset-kernel.o_binary` 580.178.04, md5 `538850531982478adae6671163c4e432`
(`~/dev/nvdriver/target/stock-580-kmods/nvidia-modeset/`). Symbols are obfuscated (`_nvNNNNNNkms`);
addresses below are `.text`/`.rodata` section offsets. Tool: `objdump -dr` + `readelf -rsW` on asus-tuf
(REA MCP here only offers Hopper on the Mac; the disassembly is the same static evidence). Disassembly reproducible with `objdump -dr` on that object.
Tags: **[A]** read directly from instructions/relocations/data. **[I]** inference (names, enum meanings).

## HAL / class map  [A]

Class table in `.rodata` (stride 0x350, `{hal ptr @+0, class @+8, ...}`), relocations at 0x2c908..0x2e388:

| class | HAL table (sym @ .rodata) |
|---|---|
| CC7D, CB7D, CA7D | `_nv002780kms` @0x28fa0 |
| C97D | `_nv002779kms` @0x29200 |
| C77D, C67D | `_nv002778kms` @0x27700 |
| C57D | `_nv002777kms` @0x27960 |
| C37D | `_nv002776kms` @0x27bc0 |
| 987D | `_nv002769kms` @0x27320 |

Tables are 0x248 bytes. HAL pointer lives at `pDevEvo+0xc20`.
- slot 0xd0 = SetDither: `_nv000312kms` (.text 0x19370) in C3/C5/C6 tables; `_nv000313kms` (0x27400) in C9/CA tables.
  The two are byte-for-byte the same except the head stride: `shl $0xa` (0x400) vs `shl $0xb` (0x800).
- slot 0x80 = SetOutputLut: `_nv000339kms` (0x2cd00) in **both** C9 (0x29280) and CA (0x29020) tables.
- slot 0xa0 = SetCursorImage: `_nv000307kms` (0x24f50) for C3/C5/C6, `_nv000308kms` for C9/CA.

## Q1 HEAD_SET_DITHER_CONTROL

### HAL `_nv000312kms` / `_nv000313kms` = EvoSetDitherC3 (args: pDispEvo, head, enabled, type, algo, updateState)  [A]
```
ctrl = 0
if (enabled) ctrl = (type==0) ? 0x01 : (type==1) ? 0x11 : 0     ; type 2/3/other -> 0 (ENABLE off)
ctrl |= algo<<8 for algo 1..4 (1->0x100, 2->0x200, 3->0x300, 4->0x400); algo 0/other -> nothing
method = 0x2018 + head*0x400 (C3/C5/C6/C7)  |  0x2018 + head*0x800 (C9/CA/CB/CC); header (m & 0xfffc)|0x40000, 1 data dword
```
Layout: ENABLE bit 0, BITS bits 5:4 (0 = TO_6, 1 = TO_8), MODE bits 10:8 (raw RM algo number), no PHASE field set (bits 15:12 always 0).
The HAL itself maps RM algo n to MODE n one-to-one (so RM ERR_ACC 0/1 would give MODE 0/1).

### `_nv003238kms` (0x311c0) = nvSetDitheringEvo(pDispEvo, head, &curDither{u8 enabled@0, depth@4, mode@8}, updateState)  [A]
```
algo = mode==1 ? 2 : mode==2 ? 3 : mode==3 ? 4 : 0xffffffff ; then 0xffffffff -> 2
type = depth==1 ? 0 : depth==2 ? 1 : 3
hal->SetDither(pDispEvo, head, enabled, type, algo, updateState)   (call *0xd0(hal) at 0x3125a)
```
So the HAL only ever gets algo 2/3/4. **MODE is always DYNAMIC_2X2 (2), STATIC_2X2 (3) or TEMPORAL (4); ERR_ACC modes are never programmed.**

### `_nv002668kms` (0x31010) = nvChooseDitheringEvo(pConnectorEvo, bpc, arg3, &requested, &current)  [A]
RM OR info is at `pConnectorEvo+0xe0` (ditherType) and `+0xe4` (ditherAlgo):
- depth from RM: type 0 -> 1 (6 bit), type 1 -> 2 (8 bit), else 0.
- mode from RM: algo 2 -> 1, 3 -> 2, 4 -> 3, **else (0 DYNAMIC_ERR_ACC, 1 STATIC_ERR_ACC, UNKNOWN) -> 0** (and then nvSetDitheringEvo turns 0 into DYNAMIC_2X2).
- requested AUTO (state 0): enabled = (RM type != 3/OFF). ENABLED(1) -> 1, DISABLED(2) -> 0 (written as {0,0,0}).
- `pConnectorEvo+0xa0 != NULL` (DP path [I: pDpLibConnector]) with AUTO and bpc != 0: bpc <= 8 -> enabled; depth AUTO: bpc <= 6 -> 6 bit, bpc <= 8 -> 8 bit.
  bpc == 0 on DP: depth -> 8 bit, enabled forced.
- arg3 == 3 and bpc <= 8 (non-DP), or arg3 == 3 on DP: depth -> 8 bit, enabled forced. [I: arg3 = current colorSpace, 3 = YCbCr420.]
- Each enabled path writes enabled = 1 and mode = requested mode if 2/3, else RM-derived mode (requested 1 -> 1).
- Inputs: the output (wire) `colorBpc` (proposed api head +0x294) and +0x29c. **The surface format is not an input.**

### Write count  [A] + [I]
The only code that encodes method 0x18 (`lea 0x2018(head<<n)`) is the two SetDither HAL bodies. The HAL slot is called only from
`_nv003238kms`, which has two callers:
- `_nv000588kms` (0x59710, per-hw-head modeset apply, call at 0x59fff, between `_nv002909kms` and `_nv002837kms`): one call per hw head.
- `_nv000772kms` (0x3af30): attribute-change path. It calls `_nv002668kms` and then SetDither per hw head, with its own update. It is not on the modeset path.

**So stock writes HEAD_SET_DITHER_CONTROL once per hw head per modeset Core UPDATE.** [I for "once per update": I did not exhaustively prove `_nv000588kms` runs only once per head per update.]

### Values for AUTO, RGB, NVCA7D/NVC97D (the same HAL code, head stride 0x800)
- **DP, 8 bpc link:** `0x00000211` when RM algo is 0/1/2/UNKNOWN; `0x311` for RM STATIC_2X2; `0x411` for TEMPORAL. The RM type does not matter.
- **DP, 10 bpc link:** taken from RM: type 8BIT -> `0x11|m`, 6BIT -> `0x01|m`, OFF -> `0x00000200`, where m = 0x200/0x300/0x400 as above.
- **HDMI (any bpc, RGB):** taken from RM the same way: OFF -> `0x200`; 8BIT + ERR_ACC/UNKNOWN algo -> `0x211`.
- **The 8 bpc vs 10 bpc (A2B10G10R10) surface makes no difference.** Only the link colorBpc does.
- **Disabled is written as `0x00000200`, not 0.**

### Effect on the clean-room code
- `nvdisp_dither_control()` (~5707) matches stock's mapping: whitelist 2/3/4, UNKNOWN -> DYNAMIC_2X2, disabled -> 0x200, DP bpc rule.
  Two divergences:
  - It passes `is_10bpc ? 10 : 8` (surface-derived) as bpc. Stock uses the output colorBpc, so a DP 8 bpc link scanning a 10 bpc surface gives 0x211 in stock.
  - It has no YCbCr420 branch.
- The CA7D block (~8170) writes method 0x18 a second time, with 0x11 or 0. Stock has a single write. Stock never produces 0x11 (MODE is always 2..4) and writes 0x200 rather than 0 when disabled. It should be removed.

## Q2 Output LUT, NVC97D / NVCA7D Core: `_nv000339kms` (0x2cd00) = EvoSetOutputLutC9  [A]
Args: (pDevEvo, sd, head, pOutputLut{surf@0, offset@8, vss@0x10, lutEntries@0x14, fromOverride@0x18}, fpNormScale, updateState, bypassComposition (stack)).
Caller `_nv002937kms` (call at 0x48d31): pOutputLut = flipState+0x1218, fpNorm = +0x1238, bypass = bit0 of byte +0x104 in the per-head 0x4e8-stride state.
Head methods use `head<<11` (stride 0x800) and the **same function serves C9 and CA**, so the CA7D offsets equal C97D's:
OCSC0CONTROL 0x240, OLUT_CONTROL 0x280, SURFACE_ADDRESS_HI_OLUT 0x158, LO 0x15c, OLUT_FP_NORM_SCALE 0x284.

Flow:
1. No client surface: size = 0x401 and offset = 0x2100. Then `_nv003253kms(…)`:
   - bypass -> surface = NULL, disableOcsc0 = 1.
   - client LUT enabled -> keep it.
   - otherwise `_nv003254kms` (0x15590), the default LUT: surface = `pDevEvo+0x10d0` default LUT surface, offset 0x2100.
     SDR: CPU-fills an identity ramp (i*0x40, 1024 + 1 entries at +0x2120), size 0x401, vss 0.
     tf == PQ (head +0x464 == 2): PQ LUT, size 0x151, VSS, disableOcsc0, fpNorm 0x20c49ba.
   For SDR the enable flag passed is 0 when no client surface; with fromOverride == 0 and tf (+0x4b4) == 2 it is also 0.
2. roundingFix = `nvkms_output_rounding_fix()` (module param `output_rounding_fix`, **default true**, nvidia-modeset-linux.c:72).
   - disableOcsc0: write OCSC0CONTROL = 0 and roundingFix = 0.
   - Otherwise `_nv000334kms` writes the 12 OCSC0 coefficients (0x244.., one burst), and `_nv002767kms` keeps roundingFix = 1 only if
     fix param && tf (+0x4b4) == 0 && per-sd head `0x1a68` (copy of the client outputLut.pLutSurfaceEvo) == NULL (adds offsets to the matrix), else 0.
3. OLUT_CONTROL = ((size+4)<<8 & 0x7ff00) | (vss ? 0x1 : 0x8 | (roundingFix ? 0 : 1)).
4. SURFACE_ADDRESS_HI_OLUT = addr>>32 and LO = (addr & ~0xf) | target | 1, where addr = surf->base + offset.
   target: surf mem type 0 -> 0x4 (VIDMEM); type 1 -> 0xc, or 0 if `pDevEvo+0x9a9` bit 0x20 is set; NULL surface -> HI = 0, LO = 0.
5. FP_NORM_SCALE = fpNormScale.
6. If !disableOcsc0: OCSC0CONTROL = 1.

**What stock writes for an SDR head with no client OLUT:**
- **bypassComposition = 0** (the normal case [I]): OCSC0 coeffs, then OLUT_CONTROL = **`0x00040508`** (default rounding fix on, tf NONE).
  It would be `0x00040509` only with `output_rounding_fix=0` or tf != NONE.
  SURFACE_ADDRESS_HI/LO_OLUT = **the default LUT surface + 0x2100, ENABLE=1** (not 0/0), then FP_NORM_SCALE, then OCSC0CONTROL = 1.
- **bypassComposition = 1:** OCSC0CONTROL = 0, OLUT_CONTROL = `0x00040509`, HI = 0, LO = 0, FP_NORM_SCALE = arg, no OCSC0CONTROL = 1.
  The clean-room `kms_hw_push_output_lut_off_core` matches this path exactly (order and values; FP_NORM 0xffffffff is the arg from callers such as `_nv000328kms`).

So 0x00040509 + 0/0 is right only for the bypassComposition path (or for no default LUT surface, which stock does not handle: `_nv003254kms` dereferences `pDevEvo+0x10d0` unconditionally).

## Q3 Cursor disabled on NVC37D  [A]
`_nv000307kms` (C3/C5/C6 slot 0xa0) writes, in order:
- PRESENT_CONTROL_CURSOR (0x2098 + head*0x400) = 0;
- burst of 4 at 0x2088 (CONTEXT_DMA_CURSOR0/1, OFFSET_CURSOR0/1);
- CONTROL_CURSOR 0x209c = value from `_nv002822kms` (0x24de0) [I: nvEvoGetHeadSetControlCursorValueC3];
- 0x20a0 composition.

`_nv002822kms(pDevEvo, pSurf, &val)`: pSurf == NULL -> **val = 0x000000cf** (ENABLE = 0, FORMAT = A8R8G8B8).
With a surface: 0x800000cf | (size<<8) (32/64/128/256 -> 0, 0x100, 0x200, 0x300). The C9/CA cursor HAL `_nv000308kms` calls the same helper.
**Stock writes 0xcf, not 0.**

## Not settled
- Which head state sets bypassComposition (bit0 of +0x104, 0x4e8-stride head struct) and whether a DRM SDR modeset ever sets it.
- Whether `_nv002937kms` (and so SetOutputLut) runs on every Core UPDATE or only when the LUT-update flags (+0x1244) say so.
- Enum names (RM type/algo, kms depth/mode, colorSpace for arg3 == 3, tf at +0x4b4) are inferred from the code's value usage, not from strings.
- The RM OR_GET_INFO dither type/algo GSP returns for a given HDMI/DP link (needs a live [O] capture).

## Applied in #1009

- Q1: the CA7D-only second `HEAD_SET_DITHER_CONTROL` write (0x11 / 0, values stock never produces)
  is removed; the single write from `nvdisp_dither_control()` remains. Its `bpc` argument is already
  the link depth validation settled on (the 10 bpc request, or 8 after the rgb8 policy and master's
  10->8 fallback; a relit dark head uses the depth recorded at acceptance), the same value that sets
  OR PIXEL_DEPTH, so a
  DP 8 bpc link scanning a 10 bpc surface gets 0x211, as in stock. The YCbCr420 rule cannot trigger:
  the modeset only drives RGB 4:4:4.
- Q2: the C9/CA no-LUT push (OCSC0CONTROL 0, OLUT_CONTROL 0x00040509, HI/LO 0/0, FP_NORM_SCALE) is
  stock's bypass form, with offsets confirmed for both C97D and CA7D. Stock's default-LUT form
  (identity surface, 0x00040508) on C9/CA is not implemented: follow-up.
- Q3: cursor disabled = 0xcf on C37D confirmed.
