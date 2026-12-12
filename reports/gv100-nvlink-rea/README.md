# GV100 Per-Link NVLink Discovery, Bring-Up, RM Controls, and CE Auto-Config REA

Clean-room reverse-engineering derivation supporting GV100 per-link PTOP/IOCTRL NVLink
discovery, partial-link PLL/reset gating, RM NVLink control filtering, and the
`NV_CE_PCE2LCE_CONFIG` / `NV_CE_GRCE_CONFIG` auto-configuration table in:

- `src/nvidia/src/gpu/nvlink_gv100.rs`
- `src/nvidia/src/gpu/nvlink.rs`
- `src/nvidia/src/rmapi/gpu.rs`
- `src/nvidia/kernel/rmapi_engine.rs`
- `src/nvidia/kernel/rmapi_node.rs`

## Binary Provenance

- **Binary:** `nv-kernel.o_binary` (NVIDIA proprietary Linux driver `580.178.04`, x86-64 `ET_REL`)
- **Size:** `112,677,456` bytes
- **SHA-256:** `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`
- **Relevant ELF sections:**
  - `.text` (`shndx=1`): VA `0x00000000`, file offset `0x00000040`, size `0x00e7e864`
  - `.data` (`shndx=3`): VA `0x00e7e880`, file offset `0x00e7e8c0`, size `0x0019edd0`
  - `.rodata` (`shndx=5`): VA `0x0101d660`, file offset `0x0101d6a0`, size `0x04eb4b20`
- **Address convention:** All function VAs below are exact `.text` ELF symbol offsets (`readelf -Ws` / `objdump -dr`).
  Ghidra loads relocatable `nv-kernel.o_binary` with image base `+0x00100000`, so `.data + 0x10c20`
  (ELF VA `0x00e8f4a0`, file offset `0x00e8f4e0`) appears in Ghidra as `DAT_00f8f4a0`.

## Evidence Categories (`AGENTS.md §1.3`)

- **`[D]` Static disassembly / ELF inspection:** Directly verified from `nv-kernel.o_binary` via `readelf`, `objdump -dr`, and raw `.data`/`.rodata` bytes, reproducible with [`verify_nvlink_gv100_rea.py`](verify_nvlink_gv100_rea.py).
- **`[T]` Live silicon observations:** Empirical notes from physical Tesla V100-SXM2 / Quadro GV100 hardware kept strictly separate from `[D]` static derivations.

## Reproducible Verification

Run the bundled verifier against a local copy of stock `580.178.04` `nv-kernel.o_binary`:

```sh
python3 reports/gv100-nvlink-rea/verify_nvlink_gv100_rea.py --strict /path/to/nv-kernel.o_binary
```

Without `--strict`, the script skips cleanly if no stock binary is present locally. Pass `--dump-table` to print all 20 decoded `DAT_00f8f4a0` entries.

---

## Verified Symbol Index (`[D]`)

| Symbol | ELF `.text` VA | Size (B) | Derived Role |
|---|---:|---:|---|
| `_nv047218rm` | `0x007ddad0` | 567 | PTOP `NV_PTOP_DEVICE_INFO(0..63)` (`0x22700`) scan for `TYPE_ENUM == 0x12` (`IOCTRL`) |
| `_nv047224rm` | `0x007e81a0` | 2223 | `ioctrlDiscover_GV100`: IOCTRL discovery table walk (`device == 0x0b` DLPL, PLL pairing) |
| `_nv038017rm` | `0x007e9140` | 55 | `ioctrlGetInitDisabledLinks_GV100`: reads `(RD32(priBase + 0x148) >> 16) & 0x3f` |
| `_nv038504rm` | `0x007e9180` | 176 | Updates `IOCTRL_DISABLE_RESET` (`priBase + 0x148`) bits `[21:16]` |
| `_nv038431rm` | `0x007e8eb0` | 229 | Pulses per-link `IOCTRL_DEBUG_RESET` (`priBase + 0x144`) bits `[5:0]` |
| `_nv038406rm` | `0x007e8de0` | 203 | `ioctrlRemoveLinkReset_GV100`: deasserts link + `pllMasterLinkId` in `IOCTRL + 0x140` `[13:8]` |
| `_nv038145rm` | `0x007ee900` | 299 | Enables `DLPL + 0x18` bit 31 (`0x8000_0000`) per link |
| `_nv038279rm` | `0x007eb860` | 778 | `ioctrlSetupLinkPlls_GV100`: PLL master `INITPLL`, `IOCTRL+0x800`, refclk switch, `INITPHY` |
| `_nv047367rm` | `0x007e7cf0` | 178 | Maps NVLink speed enum to MINION `INITPLL` opcode (`0x20` = 25.78125 Gbps) |
| `_nv037939rm` | `0x007e9020` | 138 | Sets `IOCTRL + 0x800 |= 0x40` between `INITPLL` and TX clock switch |
| `_nv038543rm` | `0x007df6f0` | 23 | HAL trampoline `pClk = *(pGpu + 0x2058); jmp *(pClk + 0x610)` |
| `_nv021147rm` | `0x00240ad0` | 792 | `clkNvlinkInitPll_GV100`: `0x132410`, `PTOP_NVLINK_REFCLK_CFG` (`0x22424`), `0x132420/24` poll |
| `_nv038149rm` | `0x007e8bd0` | 255 | Pre-MINION IOCTRL clock-gating init (`IOCTRL+0x240 + link*0x14`, `IOCTRL+0x220` `|= 0xf`) |
| `_nv038156rm` | `0x007efd70` | 109 | Pre-MINION MIF init (`MIF + 0x4b0 = 0x3`) |
| `_nv038282rm` | `0x007eb060` | 91 | MINION interrupt enable (`MINION+0x81c = 0`, `MINION+0x818 = 0xf`) |
| `_nv038296rm` | `0x007ea2f0` | 816 | MINION Falcon bootstrap & `MINION_STATUS` (`+0x830`) `& 0xff == 1` poll |
| `_nv038151rm` | `0x007e92f0` | 405 | Per-link NVLMIF init (`+0xa90=3`, `+0xa88=3`, `+0xdfc=1`, `+0xa7c=1`) |
| `_nv038166rm` | `0x007ec000` | 693 | Per-link NVLTLC init (`+0xf0c/f24/f04/f1c/70c/704`) |
| `_nv038447rm` | `0x007fa8c0` | 617 | RXCAL enable (`DLPL + 0x281c |= 1`) & completion poll |
| `_nv037898rm` | `0x007ef530` | 297 | `TX_DATA_READY`: MINION `DLCMD` `3` (`INITLANEENABLE`) -> `4` (`INITDLPL`) |
| `_nv038499rm` | `0x007f8120` | 3051 | MINION link negotiation / state transition dispatcher |
| `_nv038539rm` | `0x007e0e10` | 2171 | `SUBLINK_CHANGE` (`DLPL + 0x44`) trigger & status bits `[1:0]` poll |
| `_nv020159rm` | `0x00222850` | 161 | PTRIM NVLink clock switches `0x1371c8` / `0x1371cc` |
| `_nv020782rm` | `0x00241170` | 109 | PTRIM NVLink UPHY config `0x1371c4` (`|= 0x30000`, `&= ~0x3`) |
| `_nv047698rm` | `0x007e6f70` | 301 | `nvlinkStateLoad_GV100` orchestrator |
| `_nv039739rm` | `0x0017aaf0` | 758 | `ceGetAutoConfigTable_GV100`: queries `DAT_00f8f4a0` (20 × `0xd4`), builds PCE2LCE/GRCE |
| `_nv039709rm` | `0x0017aa20` | 115 | Table matcher called by `_nv039739rm` (`vtable +0x180`) |
| `_nv019124rm` | `0x0016d1e0` | 957 | CE PCE2LCE/GRCE top-level update path |
| `_nv057428rm` | `0x00bffc70` | 16 | `0x20803001` `.rodata` control table thunk (`jmp *(Subdevice + 0x1d0)`) |
| `_nv057429rm` | `0x00842550` | 23 | `Subdevice + 0x1d0` target; extracts `pGpu` and tail-jumps to `_nv047202rm` |
| `_nv047202rm` | `0x00841ff0` | 1369 | `0x20803001` (`GET_NVLINK_CAPS`) implementation (`lenMasks = 1` at `+0x10`/`+0x20`) |
| `_nv057433rm` | `0x008427b0` | 3902 | `0x20803002` (`GET_NVLINK_STATUS`) implementation |
| `_nv021657rm` | `0x008425d0` | 191 | `NV2080_CTRL_NVLINK_LINK_MASK` encoder (`lenMasks = 1` + 64-bit mask) |
| `_nv058344rm` | `0x007d2c00` | 398 | `0x2080300c` (`SET_POWER_STATE`) handler; validates `linkId` against `pNvlink->0xc88` |
| `_nv058284rm` | `0x007d2fb0` | 430 | `0x2080300e` (`GET_POWER_STATE`) handler; validates `linkId` against `pNvlink->0xc88` |
| `_nv058342rm` | `0x007d5bb0` | 504 | `0x20803023` handler; validates `linkId` against `pNvlink->0xc88` and `params[4] <= 6` |

---

## 1. PTOP IOCTRL Discovery (`_nv047218rm`, `[D]`)

`_nv047218rm` (`0x7ddad0`, 567 bytes) scans `NV_PTOP_DEVICE_INFO(0..63)` at BAR0 `0x22700 + 4*i` to locate `IOCTRL` entries and populate `pNvlink->0x850` (array of 12-byte `{ valid: u8, priBase: u32, intr: u8, reset: u8 }` records):

```asm
7ddb75: lea    0x22700(,%r15,4),%ecx     ; BAR0 offset = NV_PTOP_DEVICE_INFO(i), i = 0..0x3f
7ddb85: call   _nv053907rm              ; RD32(bar0, offset)
7ddb8c: and    $0x3,%edx                ; entry_type = word & 3
7ddb8f: cmp    $0x2,%edx                ; 2 -> ENUM (intr [19:15], reset [13:9])
7ddb98: cmp    $0x3,%edx                ; 3 -> TYPE_ENUM
7ddba1: shr    $0x2,%edx
7ddba4: and    $0x1fffffff,%edx
7ddbaa: cmp    $0x12,%edx               ; TYPE_ENUM == 0x12 (NV_PTOP_DEVICE_INFO_TYPE_ENUM_IOCTRL)
7ddbaf: test   %eax,%eax                ; bit 31 = CHAIN
7ddbb1: js     7ddcb0                   ; mark record active; wait for chained DATA word (entry_type == 1)
...
7ddc91: and    $0xfff000,%esi           ; entry_type == 1 -> priBase = word & 0x00fff000 (0xa00000 on GV100)
7ddc97: mov    %esi,0x4(%rbx,%rdx,4)    ; store priBase
7ddc9b: test   %eax,%eax                ; bit 31 == 0 terminates chained record
```

If no valid record has a non-zero `priBase`, `_nv047218rm` frees the buffer and returns `0x56` (`NV_ERR_NOT_SUPPORTED`).

**Derived handler logic (`gv100_find_ioctrl_pri_base`):**
- Walk `0x22700 + 4*i` for `i in 0..64`.
- Reject the entire scan on any PRI/bus fault word (`u32::MAX` or `0xbad*`) -> `PtopIoctrlLookup::Faulted` (fail closed).
- Track `TYPE_ENUM == 0x12` (`entry_type == 3`) and `priBase = w & 0x00ff_f000` (`entry_type == 1`) across chained words (`bit 31 == 1`), committing on `bit 31 == 0`.
- Distinguish populated PTOP without IOCTRL (`PtopIoctrlLookup::Absent`, e.g. PCIe-only V100 / TITAN V) from an all-zero unpopulated mock fixture (`PtopIoctrlLookup::Unpopulated`).

---

## 2. IOCTRL Discovery Table Walk (`_nv047224rm`, `[D]`)

`_nv047224rm` (`0x7e81a0`, 2223 bytes) reads the IOCTRL discovery table starting at `priBase` (`0x00a0_0000` on GV100):

```asm
; Verify header record device == 1 (IOCTRL)
7e81fe: call   _nv053907rm              ; RD32(priBase + 0)
7e8203: shr    $0x2,%eax
7e8206: and    $0x3f,%eax
7e8209: cmp    $0x1,%eax                ; device == 1 (IOCTRL), else return 0x56
...
; Read table length from priBase + 4 bits [29:24]
7e8254: add    $0x4,%ecx
7e8257: call   _nv053907rm              ; RD32(priBase + 4)
7e825c: shr    $0x18,%eax
7e8261: and    $0x3f,%eax               ; table_size (count of 32-bit words)
...
; Parse entry_type = word & 3 across i = 0..table_size:
;   1 (CONFIG, bit 31 set): device = (w >> 2) & 0x3f, id = (w >> 8) & 0xff, version = (w >> 20) & 0x7ff
;   2 (DATA1): priBase = w & 0xfff000, intr = (w >> 7) & 0x1f, reset = (w >> 2) & 0x1f
;   3 (DATA2, sub == 1): isPllMaster = (w >> 15) & 1, pllMasterId = (w >> 8) & 0x7f
;   bit 31 == 0 terminates each chained record.
...
; Build discovered link mask from valid records with device == 0x0b (DLPL):
7e8380: cmpb   $0x0,(%rbx)              ; valid != 0
7e8385: cmpb   $0xb,0x1(%rbx)           ; device == 0x0b (NV_IOCTRL_DISCOVERY_DEVICE_DLPL)
7e838b: movzbl 0x2(%rbx),%ecx           ; link_id = record.id
7e8391: shl    %cl,%edx                 ; 1 << link_id
7e8393: or     %edx,%r14d               ; discovered_mask |= 1 << link_id
```

Records with `device == 0x0b` also populate each link's `pllMasterLinkId` (`+0xd24`) and `pllSlaveLinkId` (`+0xd25`), pairing links `(0, 1)`, `(2, 3)`, `(4, 5)` onto even PLL masters `0`, `2`, `4`.

---

## 3. Init-Disabled Link Mask (`_nv038017rm`, `_nv038504rm`, `[D]`)

`_nv038017rm` (`0x7e9140`, 55 bytes) reads `NV_IOCTRL_DISABLE_RESET` (`priBase + 0x148`) and extracts bits `[21:16]`:

```asm
7e915c: lea    0x148(%rax),%ecx         ; priBase + 0x148 (0x00a0_0148)
7e9162: call   _nv053907rm              ; RD32
7e916e: shr    $0x10,%eax               ; >> 16
7e9171: and    $0x3f,%eax               ; 6-bit mask of init-disabled GV100 links
7e9174: shl    %cl,%eax                 ; shift by IOCTRL localLinkShift (0 on GV100)
```

`_nv038504rm` (`0x7e9180`, 176 bytes) writes the same `[21:16]` field (`and $0xffc0ffff`, `or ((mask << 16) & 0x3f0000)`).

**Derived handler logic (`gv100_try_discover_ioctrl_links`):**
- Walk the IOCTRL table for `device == 0x0b` (`DLPL`) entries with `id < 6`, rejecting on any PRI fault word.
- Read `priBase + 0x148`; if faulted return `None`, else clear `((dis >> 16) & 0x3f)` from the discovered mask.

---

## 4. Per-Link PLL, Refclk, Reset, and Bring-Up Gating (`[D]`)

### 4.1 `ioctrlSetupLinkPlls_GV100` (`_nv038279rm`, `0x7eb860`)
- Calls `_nv047367rm` (`0x7e7cf0`) to map link speed enum to the MINION `INITPLL` subcommand (`0x20` = 25.78125 Gbps for GV100).
- Loops over set bits in `linkMask`, loading `pllMaster` (`+0xd24`) and `pllSlave` (`+0xd25`):
  - Only sends `DLCMD_INITPLL` (`0x20`) to `pllMaster` (`0`, `2`, or `4`) when at least one link in `(master, master + 1)` is requested and neither link in the pair is already active/SWCFG; records completion in `pNvlink->0x30690`.
- Calls `_nv037939rm` (`0x7e9020`): reads `IOCTRL + 0x800`, ORs `0x40`, writes back.
- Calls `_nv038543rm` (`0x7df6f0`) -> `_nv021147rm` (`clkNvlinkInitPll_GV100`).
- Loops over set bits in `linkMask` and issues `DLCMD_INITPHY` (`0x1`).

### 4.2 `clkNvlinkInitPll_GV100` (`_nv021147rm`, `0x240ad0`)
Exact instruction sequence:
```asm
240b35: mov    $0x132410,%ecx           ; PTRIM_SYS_NVLINK_PLL_CTRL |= 0x1000
240b50: or     $0x10,%ah
...
240b63: mov    $0x22424,%ecx            ; PTOP_NVLINK_REFCLK_CFG
; For each link in 0..6 present in linkMask (%r12d):
240bd1: movzbl (%r8),%ecx               ; pllMasterLinkId (0, 2, or 4)
240bdc: shr    $1,%cl                   ; pair bit index = master >> 1 (0, 1, or 2)
240be4: shl    %cl,%eax                 ; 1 << (master >> 1)
240be6: or     %eax,%r10d               ; OR into bits [2:0] (preserving prior bits)
240bed: or     %eax,%r15d               ; OR into bits [12:10] (preserving prior bits)
...
240c15: and    $0xffffe3f8,%r8d         ; replace [2:0] and [12:10]
240c30: and    $0xffffdfff,%r8d         ; clear bit 13
240c37: or     $0x10,%r8d               ; set bit 4 -> write 0x22424
...
; For each enabled link: clear bit 0 of 0x132420 + link*0x10, poll bit 5 (0x20) of 0x132424 + link*0x10 == 0
240c7c: add    $0x132420,%r15d
240c93: and    $0xfffffffe,%eax
240d16: add    $0x132424,%ecx
240d21: test   $0x20,%al
```
This derives `gv100_pll_bits(mask)` and `enable_nvlink_refclk_masked`: e.g. a 2-link board (`0x03`) writes `0x0411` instead of `0x1c17`, and an odd-only link (`0x02`) still activates PLL pair 0 (`master = 0`).

### 4.3 `ioctrlRemoveLinkReset_GV100` (`_nv038406rm`, `0x7e8de0`)
```asm
7e8e24: movzbl 0xd24(%r13,%rdx,1),%r15d ; pllMasterLinkId for linkId
7e8e38: lea    0x140(%rax),%ecx         ; RD32(IOCTRL + 0x140)
7e8e53: shr    $0x8,%eax                ; bits [13:8]
7e8e5e: and    $0x3f,%eax
7e8e68: bts    %r9d,%eax                ; deassert linkId reset
7e8e78: bts    %r15d,%eax               ; ALSO deassert pllMasterLinkId reset!
7e8e7c: shl    $0x8,%eax                ; write back to IOCTRL + 0x140
```
This derives `reset_mask = mask | gv100_pll_master_mask(mask)` so even an odd-only unfused link mask (`0x02`) releases its PLL master (`0x01`) out of reset before `DLCMD_INITPLL`.

### 4.4 Per-Link Debug Reset, DLPL Enable, and Pre-/Post-MINION Helpers
- `_nv038431rm` (`0x7e8eb0`): clears and sets `1 << linkId` in `IOCTRL + 0x144` bits `[5:0]` with inter-step delay.
- `_nv038145rm` (`0x7ee900`): sets bit 31 (`0x8000_0000`) of `DLPL[link] + 0x18`.
- `_nv020159rm` (`0x222850`) / `_nv020782rm` (`0x241170`): PTRIM clock switches `0x1371c8`/`0x1371cc` and UPHY config `0x1371c4` (`|= 0x30000`, `&= ~3`).
- `_nv038149rm` (`0x7e8bd0`) / `_nv038156rm` (`0x7efd70`) / `_nv038282rm` (`0x7eb060`) / `_nv038296rm` (`0x7ea2f0`): IOCTRL clock-gating (`+0x240 + link*0x14`, `+0x220`), MIF (`+0x4b0 = 3`), MINION interrupts (`+0x81c/818`), and MINION boot poll (`+0x830 & 0xff == 1`).
- `_nv038447rm` (`0x7fa8c0`), `_nv037898rm` (`0x7ef530`), `_nv038166rm` (`0x7ec000`), `_nv038151rm` (`0x7e92f0`), `_nv038499rm` (`0x7f8120`), `_nv038539rm` (`0x7e0e10`): per-link RXCAL (`DLPL+0x281c |= 1`), `INITLANEENABLE (3)` -> `INITDLPL (4)`, TLC/MIF init, MINION training, and `SUBLINK_CHANGE` (`DLPL+0x44`) poll.

---

## 5. GV100 Copy Engine `PCE2LCE` / `GRCE` Auto-Config Table (`DAT_00f8f4a0`, `[D]`)

`_nv039739rm` (`0x17aaf0`, 758 bytes) queries the static 20-entry GV100 table at ELF `.data + 0x10c20` (ELF VA `0x00e8f4a0`, Ghidra `DAT_00f8f4a0`, file offset `0x00e8f4e0`, stride `0xd4` = 212 bytes):

```asm
17ac93: mov    $0x14,%r8d               ; 20 entries
17aca4: mov    $0x0,%rcx                ; R_X86_64_32S .data+0x10c20 (DAT_00f8f4a0)
17acab: call   *(%r12 + 0x180)          ; _nv039709rm matcher
17acb0: test   %al,%al
17acb2: je     17ada8                   ; miss -> fallback index 0 (PCIe default)
...
; Copy pceLceMap[0..numPces] from entry + 0x10 (.data + 0x10c30)
; Transform grceConfig[0..numGrces] from entry + 0x70 (.data + 0x10c90):
17ad6a: and    $0xf,%edx
17ad6d: or     $0x40000000,%edx         ; CE_GRCE_SHARED | (val & 0xf)
17ad73: cmp    $0xf,%esi                ; 0xf means dedicated (not shared) -> 0
17ad76: cmove  %r8d,%edx
; Store exposeCeMask from entry + 0xd0 (.data + 0x10cf0)
```

`_nv039709rm` (`0x17aa20`, 115 bytes) matches an entry iff `sysmemLinks (+0x00)`, `maxLinksPerPeer (+0x04)`, `bSymmetric (+0x0c)`, and `bSwitchConfig (+0x0d)` all match, and either `numPeers (+0x08)` matches or `bSwitchConfig != 0`.

### Decoded Stock `DAT_00f8f4a0` Entries (`0..19`, `[D]`)

| Idx | `sys` | `maxP` | `nP` | `sym` | `sw` | `expose` | `pce[0..8]` | Raw `grce[0..1]` | Encoded `NV_CE_GRCE_CONFIG` |
|---:|---:|---:|---:|---:|---:|---:|---|---|---|
| 0 | 0 | 0 | 0 | 1 | 0 | `0x00f` | `[15, 2, 3, 0, 1, 15, 15, 15, 15]` | `[15, 15]` | `[0x0, 0x0]` (PCIe-only) |
| 1 | 2 | 2 | 2 | 1 | 0 | `0x03f` | `[15, 2, 2, 3, 3, 4, 4, 5, 5]` | `[2, 3]` | `[0x40000002, 0x40000003]` |
| 2 | 3 | 3 | 1 | 1 | 0 | `0x03f` | `[15, 2, 2, 3, 3, 4, 4, 5, 5]` | `[2, 3]` | `[0x40000002, 0x40000003]` |
| 3 | 3 | 0 | 0 | 1 | 0 | `0x00f` | `[15, 1, 1, 2, 2, 3, 3, 15, 15]` | `[1, 15]` | `[0x40000001, 0x0]` |
| 4 | 2 | 0 | 0 | 1 | 0 | `0x00f` | `[15, 1, 1, 2, 2, 3, 3, 15, 15]` | `[1, 15]` | `[0x40000001, 0x0]` |
| 5 | 0 | 2 | 1 | 1 | 0 | `0x01f` | `[2, 3, 4, 4, 0, 1, 15, 15, 15]` | `[15, 15]` | `[0x0, 0x0]` (Dual NV2) |
| 6 | 0 | 3 | 1 | 1 | 0 | `0x03f` | `[2, 3, 4, 4, 4, 5, 5, 0, 1]` | `[15, 15]` | `[0x0, 0x0]` (Dual NV3) |
| 7 | 0 | 4 | 1 | 1 | 0 | `0x03f` | `[2, 2, 3, 4, 4, 4, 4, 5, 5]` | `[2, 3]` | `[0x40000002, 0x40000003]` (Dual NV4) |
| 8 | 0 | 6 | 1 | 1 | 0 | `0x03f` | `[2, 3, 4, 4, 4, 4, 4, 5, 5]` | `[5, 3]` | `[0x40000005, 0x40000003]` (Dual NV6) |
| 9 | 0 | 3 | 2 | 1 | 0 | `0x03f` | `[2, 3, 4, 5, 0, 4, 5, 0, 15]` | `[15, 0]` | `[0x0, 0x40000000]` (3-GPU NV3) |
| 10 | 0 | 4 | 2 | 0 | 0 | `0x03f` | `[2, 3, 4, 4, 4, 4, 5, 5, 0]` | `[15, 0]` | `[0x0, 0x40000000]` (3-GPU asym NV4) |
| 11 | 0 | 2 | 3 | 1 | 0 | `0x07f` | `[2, 3, 4, 4, 5, 5, 6, 6, 0]` | `[15, 0]` | `[0x0, 0x40000000]` (4-GPU mesh NV2) |
| 12 | 0 | 2 | 3 | 0 | 0 | `0x07f` | `[2, 3, 4, 4, 5, 5, 6, 6, 0]` | `[15, 0]` | `[0x0, 0x40000000]` (4-GPU asym NV2) |
| 13 | 0 | 2 | 4 | 0 | 0 | `0x0ff` | `[2, 3, 4, 4, 5, 5, 6, 7, 15]` | `[4, 5]` | `[0x40000004, 0x40000005]` (8-GPU cube) |
| 14 | 0 | 1 | 255 | 1 | 1 | `0x01f` | `[2, 3, 4, 0, 1, 15, 15, 15, 15]` | `[15, 15]` | `[0x0, 0x0]` (NVSwitch 1L) |
| 15 | 0 | 2 | 255 | 1 | 1 | `0x01f` | `[2, 3, 4, 4, 0, 1, 15, 15, 15]` | `[15, 15]` | `[0x0, 0x0]` (NVSwitch 2L) |
| 16 | 0 | 3 | 255 | 1 | 1 | `0x03f` | `[2, 3, 4, 4, 4, 5, 5, 0, 1]` | `[15, 15]` | `[0x0, 0x0]` (NVSwitch 3L) |
| 17 | 0 | 4 | 255 | 1 | 1 | `0x03f` | `[2, 3, 4, 4, 4, 4, 5, 5, 0]` | `[15, 0]` | `[0x0, 0x40000000]` (NVSwitch 4L) |
| 18 | 0 | 5 | 255 | 1 | 1 | `0x03f` | `[2, 3, 4, 4, 4, 4, 4, 5, 5]` | `[5, 3]` | `[0x40000005, 0x40000003]` (NVSwitch 5L) |
| 19 | 0 | 6 | 255 | 1 | 1 | `0x03f` | `[2, 3, 4, 4, 4, 4, 4, 5, 5]` | `[5, 3]` | `[0x40000005, 0x40000003]` (NVSwitch 6L) |

**Documented intentional divergence (`[T]` / carried from `master`):**
In entry `[13]` (8-GPU DGX-1 cube), stock `DAT_00f8f4a0[13]` leaves `pce[8] = 15` (`0xf`, unassigned).
`GV100_NVLINK_PCE2LCE` bonds spare `PCE 8` onto `LCE 3` (`[2, 3, 4, 4, 5, 5, 6, 7, 3]`) so two PCEs back `LCE 3` for bidirectional NV2 saturation (`48.2–48.5 / 96.4–97.0 GB/s` observed on Tesla V100-SXM2 `[T]`), preserving `master`'s existing behavior. Entries `[0..=12]` match stock `DAT_00f8f4a0` word-for-word.

---

## 6. RM NVLink Controls (`[D]`)

### 6.1 `.rodata` Dispatch Table (`.rodata + 0x4db0380`, 32-byte records)
Each RM control descriptor is `{ pFunc: *const fn, flags: u32, _pad: u32, cmd: u32, paramSize: u32, pClassInfo: *const _ }`:

| Record Offset | `cmd` | `paramSize` | Handler | Notes |
|---:|---:|---:|---|---|
| `.rodata + 0x4db0380` | `0x20803001` | `0x0030` | `_nv057428rm` -> `_nv057429rm` -> `_nv047202rm` | `GET_NVLINK_CAPS` (`Subdevice + 0x1d0`) |
| `.rodata + 0x4db03a0` | `0x20803002` | `0x3420` | `_nv057433rm` | `GET_NVLINK_STATUS` |
| `.rodata + 0x4db0440` | `0x2080300c` | `0x0008` | `_nv058344rm` | `SET_POWER_STATE` |
| `.rodata + 0x4db0460` | `0x2080300e` | `0x0008` | `_nv058284rm` | `GET_POWER_STATE` |
| `.rodata + 0x4db0520` | `0x20803023` | `0x0008` | `_nv058342rm` | Link control (`params[4] <= 6`) |

### 6.2 `0x20803001` (`_nv047202rm`, `0x841ff0`) — `lenMasks = 1` on Zero-Link GV100
Even when `_nv041840rm` reports no enabled links (`0x8421a0`), `_nv047202rm` still checks `pGpu->0x2320` (`KernelNvlink`). When `KernelNvlink` is constructed (GV100 / GP100), it populates `capsTbl` (`+0x00`, without the enabled bit when disabled), protocol version bytes (`+0x04` = `0x02020202` for NVLink 2.0), legacy masks (`+0x08`, `+0x0c`), and unconditionally sets `lenMasks = 1` for both extended bitmasks:

```asm
8422f4: mov    %eax,0x8(%rbx)           ; legacy discoveredLinkMask
...
84236f: movb   $0x1,0x10(%rbx)          ; discoveredLinks.lenMasks = 1 (even if mask == 0)
...
842494: mov    %eax,0xc(%rbx)           ; legacy enabledLinkMask
...
84250b: movb   $0x1,0x20(%rbx)          ; enabledLinks.lenMasks = 1 (even if mask == 0)
```

### 6.3 `0x2080300c`, `0x2080300e`, `0x20803023` — Enabled-Link Mask Validation
All three handlers validate `linkId < numLinks` AND test the requested link bit against `pNvlink->0xc88` (`enabledLinks`), returning `0x1f` (`NV_ERR_INVALID_ARGUMENT`) when the link is absent or disabled:

- `_nv058344rm` (`0x7d2c00`, `0x2080300c`): `7d2ca6: mov 0xc88(%rbx),%rdx; bt %r14,%rdx; jae 7d2d68` (`mov $0x1f,%eax`)
- `_nv058284rm` (`0x7d2fb0`, `0x2080300e`): `7d3053: mov 0xc88(%r12),%rax; bt %r14,%rax; jae 7d3108` (`mov $0x1f,%eax`)
- `_nv058342rm` (`0x7d5bb0`, `0x20803023`): `7d5c3f: mov 0xc88(%r12),%rdx; bt %rax,%rdx; jae 7d5cf8` (`0x1f`), then `7d5c55: cmp $0x6,%al; ja 7d5d71` (`0x56`)

---

## Accepted Fail-Closed Limits

The two intentionally accepted fail-closed limits on a transient BAR0 PTOP fault during first open (under `nvlink=0` with a loaded runtime, and under `runtime_engines=0` non-runtime diagnostics mode) are documented in [`docs/v100-notes.md`](../../docs/v100-notes.md#gv100-nvlink-discovery--accepted-fail-closed-limits).
