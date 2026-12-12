# Volta GV100 NvDisplay `v03_00` Core HAL — Static REA Derivation Evidence

> **Evidence Category (`[D]` Static Disassembly Only):**
> All register addresses, bitfields, shifts, errata workarounds, and hardware programming
> sequences documented here and implemented in PR `#1317` (`dp_aux.rs`, `display_kms.rs`,
> `nvdisp_instmem.rs`, `nvdisp_v0300.rs`, and `gsp_route.rs`) were derived strictly from
> static disassembly (`readelf` / `objdump`) of NVIDIA R580 `nv-kernel.o_binary` and
> verified offline with `MockBar0` unit tests.
> - **No NVIDIA source code was copied**; all Rust modules are clean-room `#![no_std]`
>   implementations.
> - **No live-silicon or hardware-parity claims are made in PR `#1317`** (hardware wiring
>   and live GV100 bring-up validation belong to follow-up PR `#1330`).

---

## 1. Binary Provenance

| Role | Binary | Size (bytes) | SHA-256 |
|------|--------|--------------|---------|
| **Primary canonical binary (R580.178.04)** | `nv-kernel.o_binary` (`stock-580.178.04`) | `112,677,456` | `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b` |
| **Companion binary (R580.196.07)** *(source of inline `_nv*rm` comment IDs)* | `nv-kernel.o_binary` (`580.196.07`) | `112,676,816` | `24c741bc9b378d66d128de985ae016a662f721bb10faa04511310bace4910f2c` |

### Cross-Version Symbol Equivalence (580.178.04 ↔ 580.196.07)

Every single one of the **54 `_nv*rm` symbols** cited in inline code comments across
`dp_aux.rs`, `display_kms.rs`, `nvdisp_instmem.rs`, and `nvdisp_v0300.rs` was cross-checked
between R580.196.07 and canonical R580.178.04 (`5269a23f...`):
- **54 / 54** have identical ELF function byte sizes (`st_size`) and identical PRI register
  immediates, bitmasks, shifts, and control flow.
- Symbol numbering shifts uniformly between the two R580 point releases (`-2` for
  `_nv020xxx.._nv030xxx`, `-6` for `_nv037xxx.._nv057xxx`, `-8` for `_nv041492rm`/`_nv041500rm`),
  and the only instruction-level differences are 8-byte internal `OBJGPU` struct field offsets
  (`0x1f60`/`0x1f70`/`0x4120` in 580.178.04 vs. `0x1f68`/`0x1f78`/`0x4128` in 580.196.07).
- All addresses, excerpts, and verification checks below target **canonical R580.178.04**
  (`5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`) directly.

---

## 2. Reproducible Automated Verification

Run the standalone verification script against canonical R580.178.04 `nv-kernel.o_binary`:

```sh
python3 reports/gv100-nvdisplay-v0300-rea/verify_nvdisp_v0300_rea.py \
  --binary /path/to/stock-580.178.04/nv-kernel.o_binary \
  --require-binary
```

It verifies:
1. Exact binary size (`112,677,456` bytes) and SHA-256 (`5269a23f...`).
2. Exact ELF `.text` virtual address (`st_value`) and byte size (`st_size`) of all **68**
   verified R580.178.04 display/PMGR/IHUB/SOR/SF/DP-AUX symbols listed in §3.
3. Presence of every derived PRI register immediate, bitmask, shift, and magic constant
   directly in `objdump -d` disassembly of each symbol (plus `.rodata`/`.text` class IDs
   `0xc370`, `0xc37d`, `0xc37e`, `0xc37b`, `0xc37a`).

---

## 3. Complete Symbol-to-Register Derivation Map (`[D]` R580.178.04)

### 3.1 Init & SW Capability Mirroring (`nvdisp_v0300.rs`)

| R580.178.04 Symbol | VA (`st_value`) | Size | Comment ID (580.196.07) | Verified Registers / Constants (`[D]`) |
|---|---|---|---|---|
| `_nv024512rm` | `0x00435c00` | `1546` | `_nv024514rm` | SW cap mirrors `0x640000`, `0x640004`, `0x640008..34`, `0x640144 + s*8`, `0x640608 + s*4` |
| `_nv022949rm` | `0x00407290` | `1515` | `_nv022951rm` | HW cap reads `0x610054`/`60`/`64`, `0x62e00c..14` → SW cap writes `0x64001c..2c` |
| `_nv024766rm` | `0x0040f400` | `78` | `_nv024768rm` | `NV_PDISP_FE_SW_HEAD_CLK_CAP(h)` at `0x6405e8 + h*4` (`[7:0]` × 10 MHz) |
| `_nv023967rm` | `0x003b8280` | `125` | `_nv023969rm` | `NV_PDISP_FE_LOCK_CAPS` at `0x610078` (bit 0 lock) |

### 3.2 Display Instance Memory (`nvdisp_instmem.rs`, `gsp_route.rs`)

| R580.178.04 Symbol | VA (`st_value`) | Size | Comment ID (580.196.07) | Verified Registers / Constants (`[D]`) |
|---|---|---|---|---|
| `_nv025114rm` | `0x003ae6f0` | `341` | `_nv025116rm` | `NV_PDISP_FE_INST_MEM0` (`0x610010`) written before `INST_MEM1` (`0x610014`, `(pa >> 16) & 0x7fffffff`); 64 KiB alignment `0xffff` |
| `_nv037474rm` | `0x002ce3a0` | `7` | `_nv037480rm` | Entry stride / unit size (`32` B / `0x20`) |
| `_nv037477rm` | `0x002ce380` | `27` | `_nv037483rm` | Total instmem size `0x10000` (64 KiB), hash table size `0x2000` (8 KiB) |
| `_nv037483rm` | `0x002ce3b0` | `23` | `_nv037489rm` | Hash table offset/size `0x2000`, descriptor region size `0xdffe` |
| `_nv037480rm` | `0x002ce3d0` | `149` | `_nv037486rm` | 10-bit hash function (`& 0x3fc`, `& 0x3c0`, `& 0x3f`, `>> 20 ^ >> 10 ^ x`, `& 0x3ff`) |
| `_nv037471rm` | `0x002ce470` | `30` | `_nv037477rm` | Hash entry word1: `(client & 0x3fff) | ((idx << 14) & 0x1ffc000) | (chn << 25)` |
| `_nv037463rm` | `0x002ce490` | `775` | `_nv037469rm` | 5-dword ContextDMA descriptor (`0x100000` block-linear bit 20, 256 B `>> 8` / `>> 40` base & limit) |

### 3.3 Channel Lifecycle, User Areas & RM Class IDs (`nvdisp_v0300.rs`, `display_kms.rs`)

| R580.178.04 Symbol | VA (`st_value`) | Size | Comment ID (580.196.07) | Verified Registers / Constants (`[D]`) |
|---|---|---|---|---|
| `_nv040104rm` | `0x002c60a0` | `749` | *(class switch)* | Volta display channel RM class IDs: `0xc37d` (Core), `0xc37e` (Window), `0xc37b` (WindowImm), `0xc37a` (Cursor PIO); `0xc370` in `.rodata` class table |
| `_nv022650rm` | `0x003ab060` | `2358` | `_nv022652rm` | Channel allocation/control (`CHNCTL`, `PBBASE`/`PBCLIENT`, `0xffff` alignment) |
| `_nv024778rm` | `0x003ae590` | `217` | `_nv024780rm` | Channel state transition polling (`CHNSTATUS` idle/dealloc/busy) |
| `_nv025144rm` | `0x003ae680` | `82` | `_nv025146rm` | Cursor PIO channel client/allocation (`0x610b2c`, `0x3fff`) |
| `_nv040163rm` | `0x002d1db0` | `533` | `_nv040169rm` | Channel teardown & `TRASH_AND_ABORT` (`0x4010`) on Core (`0x6104e0`), Win (`0x6104e4 + w*4`), WinImm (`0x610564 + w*4`), Cursor (`0x610604 + h*4`) |
| `_nv023378rm` | `0x003ae8c0` | `126` | `_nv023380rm` | Channel exception clear (`NV_PDISP_FE_EXCEPT` `0x611020 + chn*12`, `0x611024`) |
| `_nv040092rm` | `0x002d0450` | `154` | `_nv040098rm` | Display user-area mapping base & bounds (`0xffff`) |
| `_nv040094rm` | `0x002d1350` | `358` | `_nv040100rm` | `v03_00` channel number encoding (`Core=0`, `Win=1+w`, `WinImm=0x21+w`, `Curs=0x41+h`) |

### 3.4 PDISP & PMC Interrupts / Head Timing (`display_kms.rs`, `nvdisp_v0300.rs`)

| R580.178.04 Symbol | VA (`st_value`) | Size | Comment ID (580.196.07) | Verified Registers / Constants (`[D]`) |
|---|---|---|---|---|
| `_nv041492rm` | `0x002ced80` | `50` | `_nv041500rm` | `NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING(h)` at `0x611d80 + h*4`; `LAST_DATA` = bit 1 (`shr $1; and $1`) |
| `_nv041484rm` | `0x002d1800` | `163` | `_nv041492rm` | `NV_PDISP_FE_RM_INTR_DISPATCH` (`0x611ec0`), `RM_INTR_STAT_HEAD_TIMING(h)` (`0x611c00 + h*4`) |
| `_nv041475rm` | `0x002ceed0` | `623` | *(evt stat)* | `NV_PDISP_FE_EVT_STAT_HEAD_TIMING(h)` (`0x611800 + h*4`, W1C) |
| `_nv023440rm` | `0x003b41d0` | `190` | `_nv023442rm` | RM interrupt enable register dispatch: `0x611d80 + h*4` (head timing), `0x611da4`/`a8`/`ac`/`b0`/`b4` |
| `_nv024677rm` | `0x003b07c0` | `919` | `_nv024679rm` | PDISP top-level interrupt dispatch: `0x611ec0`, `0x611c30` (`CTRL_DISP`), `0x611c34` (`OR`) |
| `_nv023894rm` | `0x00434200` | `531` | `_nv023896rm` | Quiesce PDISP IRQs: `0xffffffff` to `0x611900 + h*4` (`EVT_EN_CLR_HEAD_TIMING`), `0x611960` (`EVT_EN_CLR_CTRL_DISP`), `0x611848` |
| `_nv023625rm` | `0x00421c90` | `1357` | `_nv023627rm` | Error/exception servicing: `0x612080`, `0x611848`, `0x611870`, `0x611874`, `0x610630`/`64` |
| `_nv037641rm` | `0x007a4db0` | `262` | `_nv037647rm` | PMC interrupt leaf mapping (`NV_PMC_INTR_PDISP = 1 << 26`, `NV_PMC_INTR_PMGR = 1 << 21`) |

### 3.5 Supervisor (`SV1` / `SV2` / `SV3`) State Machine (`nvdisp_v0300.rs`)

| R580.178.04 Symbol | VA (`st_value`) | Size | Comment ID (580.196.07) | Verified Registers / Constants (`[D]`) |
|---|---|---|---|---|
| `_nv024210rm` | `0x003b15a0` | `431` | `_nv024212rm` | Reads `NV_PDISP_FE_SUPERVISOR_MAIN` (`0x6107a8`) and `SUPERVISOR_HEAD(h)` (`0x6107ac + h*4`) |
| `_nv022941rm` | `0x003af120` | `387` | `_nv022943rm` | Supervisor head state decode (`0x6107ac`) & restart trigger `WR32(0x6107a8, 0x80000000)` |

### 3.6 VPLL + `VPLL_CFG2[11]` All-Head Errata & CMGR (`nvdisp_v0300.rs`)

| R580.178.04 Symbol | VA (`st_value`) | Size | Comment ID (580.196.07) | Verified Registers / Constants (`[D]`) |
|---|---|---|---|---|
| `_nv020580rm` | `0x00236800` | `76` | `_nv020582rm` | `NV_PDISP_CLK_REM_VPLL_CFG(h)` at `0x614140 + h*0x800` |
| `_nv020603rm` | `0x00221bb0` | `648` | `_nv020605rm` | VPLL programming (`0x61412c`, `0x614140`, `0xe8c0`/`0xe9c0` refclk) |
| `_nv020857rm` | `0x00227590` | `832` | `_nv020859rm` | **`[HIDDEN-580]`** loops over all heads clearing `VPLL_CFG2` (`0x61414c + h*0x800`) bit 11 (`test $0x8,%ah; and $0xf7,%ah`) before writing `0x614144`/`50`/`54` |
| `_nv021039rm` | `0x00228a60` | `575` | `_nv021041rm` | VPLL coeff (`0x614144`) and control (`0x61412c`) update sequence |
| `_nv024313rm` | `0x00367350` | `192` | *(cmgr rg)* | `NV_PDISP_FE_CMGR_CLK_RG(h)` at `0x612200 + h*4` (SAFE ↔ NORMAL) |
| `_nv056946rm` | `0x0037bfc0` | `263` | *(cmgr link)* | `NV_PDISP_FE_CMGR_CLK_LINK_CTRL(l)` at `0x612300 + l*0x20` (crossbar) |
| `_nv022896rm` | `0x003d7220` | `298` | `_nv022898rm` | `NV_PDISP_FE_CMGR_CLK_SOR_CTRL(s)` at `0x612304 + s*0x800` |
| `_nv024560rm` | `0x0039d8d0` | `106` | *(cmgr sor)* | `NV_PDISP_FE_CMGR_CLK_SOR(s)` at `0x612308 + s*0x800` (link speed) |

### 3.7 IHUB / IMP Mempool & Hidden Critical Watermarks (`nvdisp_v0300.rs`)

| R580.178.04 Symbol | VA (`st_value`) | Size | Comment ID (580.196.07) | Verified Registers / Constants (`[D]`) |
|---|---|---|---|---|
| `_nv038986rm` | `0x003be430` | `1127` | `_nv038992rm` | **`[HIDDEN-580]`** `NV_PDISP_IHUB_COMMON_CAPA` (`0x62e000`): `ENTRY_WIDTH` at **`[31:30]`** (`shr $0x1e; mov $0x20; shl %cl`), NOT `[17:16]`; reads `0x62e004`/`08`/`2c`, pools `0x628000`/`0x62c000` |
| `_nv038802rm` | `0x003e5090` | `90` | `_nv038808rm` | `NV_PDISP_IHUB_COMMON_CTL` (`0x62e024`) bit 30 (`0x40000000`) |
| `_nv038805rm` | `0x003d6350` | `499` | `_nv038811rm` | **`[HIDDEN-580]`** checks `0x612078`, computes `0x628034 = (entries * 0x2a80 + 0x18f) / 400`, writes `0x628030 = 0x60000000`, latches `0x62e018 = 0x80000000` |
| `_nv039027rm` | `0x003c0200` | `1530` | `_nv039033rm` | Window/cursor mempool allocation (`0x628000 + w*0x200`, `0x62c000 + h*0x200`) + latch `0x62e018` (`0x80000000`) |
| `_nv039035rm` | `0x003d5090` | `1280` | `_nv039041rm` | Window & cursor critical watermark ctl/level (`0x628030`/`34`, `0x62c030`/`34`, disabled `0x1fffffff`) |
| `_nv039037rm` | `0x003e6720` | `260` | `_nv039043rm` | Watermark disable / clamp mask `0x1fffffff` on `0x628034` & `0x62c034` |

### 3.8 SOR & SF DP 1.4 / HDMI 2.0 (`nvdisp_v0300.rs`)

| R580.178.04 Symbol | VA (`st_value`) | Size | Comment ID (580.196.07) | Verified Registers / Constants (`[D]`) |
|---|---|---|---|---|
| `_nv057056rm` | `0x003e9b40` | `471` | `_nv057062rm` | **`[HIDDEN-580]`** SOR power-on sequencer: `0x61c040 = 0x8000`, `0x61c060 = 0x28000`, `0x61c030` (`PD_PC=8`), `0x61c004` (`0x80000001`) |
| `_nv056929rm` | `0x003ea190` | `222` | `_nv056935rm` | **`[HIDDEN-580]`** `SOR_PLL0` (`0x61c00c + s*0x800`): `(v & 0xf0f0f0ff) | 0x05050300` |
| `_nv057078rm` | `0x003e2810` | `335` | `_nv057084rm` | **`[HIDDEN-580]`** `SOR_PLL4` (`0x61c1b8`) bit 13 bypass check; else poll `SOR_DP_PLL_STATUS` (`0x61c144`) bit 0 |
| `_nv056911rm` | `0x003e8c80` | `316` | `_nv056917rm` | `SOR_PLL2` (`0x61c014`, `0x04000008`), `SOR_DP_PADCTL` (`0x61c130`), `SOR_LANE_SEQ_CTL` (`0x61c034`) |
| `_nv025986rm` | `0x003f77d0` | `904` | `_nv025988rm` | `SOR_PLL2` (`0x61c014`, `0x04000008`), `SOR_DP_PADCTL` (`0x61c130`), `SOR_LANE_SEQ_CTL` (`0x61c034`) |
| `_nv056975rm` | `0x003916d0` | `622` | `_nv056981rm` | **`[HIDDEN-580]`** `SOR_LANE_DRIVE_CURRENT` (`0x61c118`) & `PREEMPHASIS` (`0x61c120`) lane 0 ↔ lane 2 byte swap |
| `_nv057193rm` | `0x003ea2e0` | `564` | *(preshoot)* | `NV_PDISP_SOR_LANE_PRESHOOT` (`0x61c14c + s*0x800 + j*0x80`) |
| `_nv024704rm` | `0x003922b0` | `1316` | *(dp tpg)* | `NV_PDISP_SOR_DP_TPG` (`0x61c110 + s*0x800 + j*0x80`) |
| `_nv057135rm` | `0x0037afa0` | `143` | *(dp spare)* | `NV_PDISP_SOR_DP_SPARE` (`0x61c140 + s*0x800 + j*0x80`) |
| `_nv025748rm` | `0x00425aa0` | `504` | `_nv025750rm` | `SF_DP_LINKCTL` (`0x616540`), `SOR_DP_LINKCTL` (`0x61c10c`, teardown mask `0xbf00fffa`), `SOR_PROTOCOL_CTRL` (`0x61c5e4`) |
| `_nv056555rm` | `0x003c5e00` | `330` | *(sf dp)* | `NV_PDISP_SF_DP_LINKCTL` (`0x616540 + h*0x800`) |
| `_nv056413rm` | `0x003c7db0` | `184` | *(sf dp mn)* | `NV_PDISP_SF_DP_MN` (`0x61654c + h*0x800`) |
| `_nv056510rm` | `0x00380360` | `234` | *(sf dp cfg)* | `NV_PDISP_SF_DP_CONFIG` (`0x616550 + h*0x800`) |
| `_nv056446rm` | `0x003c7e80` | `70` | `_nv056452rm` | `NV_PDISP_SF_DP_FLUSH` (`0x616554 + h*0x800`) |
| `_nv056524rm` | `0x003c6820` | `145` | *(sf hdmi)* | `NV_PDISP_SF_HDMI_CTRL` (`0x6165c0 + h*0x800`) |
| `_nv035093rm` | `0x003a0d50` | `286` | *(sor hdmi2)* | `NV_PDISP_SOR_HDMI2_CTRL` (`0x61c5bc + s*0x800`) |

### 3.9 DP AUX, Hybrid Pad, PMGR AUX IRQ & GPIO HPD (`dp_aux.rs`, `nvdisp_v0300.rs`)

| R580.178.04 Symbol | VA (`st_value`) | Size | Comment ID (580.196.07) | Verified Registers / Constants (`[D]`) |
|---|---|---|---|---|
| `_nv026153rm` | `0x009bd5e0` | `1787` | `_nv026155rm` | GV100 DP AUX base `0xe4c0`, stride `0x50`: `DATA_OUT_0` (`0xe4c0`), `ADDR` (`0xe4e0`), `CTRL` (`0xe4e4`: bit 31 `0x80000000` RESET, bit 16 `0x10000` TRANSACTREQ), `STAT` (`0xe4e8`) |
| `_nv026154rm` | `0x009be780` | `2054` | *(tu104 aux)* | TU104+ DP AUX base `0xd930`, stride `0x50`: `DATA_OUT_0` (`0xd930`), `ADDR` (`0xd950`), `CTRL` (`0xd954`), `STAT` (`0xd958`) |
| `_nv026192rm` | `0x009bc9a0` | `88` | `_nv026194rm` | `HYBRID_SPARE` (`0xe50c = 0xe4c0 + 0x4c`) bit 0 power-up/down |
| `_nv026271rm` | `0x009bcf50` | `480` | `_nv026273rm` | `HYBRID_PADCTL` (`0xe500 = 0xe4c0 + 0x40`) 2-step AUX ↔ I2C mode switch |
| `_nv026288rm` | `0x009bd580` | `86` | `_nv026290rm` | AUX HPD / pad status (`0xe4f8`, `0xe638`) |
| `_nv026401rm` | `0x009bbb90` | `757` | `_nv026403rm` | PMGR DP AUX interrupts `0xdc60` (stat), `0xdc68` (enable), `0xe4e8` bit 28 (`0x10000000` HPD_STATUS) |
| `_nv029948rm` | `0x009e87c0` | `917` | `_nv029950rm` | PMGR GPIO HPD input read: `0xd610 + pin*4`, bit 18 (`shr $0x12`) |
| `_nv029986rm` | `0x009e93e0` | `29` | `_nv029988rm` | PMGR GPIO base/stride (`0xd604`) |
| `_nv030125rm` | `0x009e74c0` | `381` | `_nv030127rm` | PMGR GPIO output/control trigger (`0xd73c`) |

---

## 4. Verbatim Disassembly Excerpts (`[D]` R580.178.04 `nv-kernel.o_binary`)

### 4.1 IHUB `ENTRY_WIDTH` at `[31:30]` (`_nv038986rm @ 0x003be430`)
```text
3be482: be 00 e0 62 00          mov    $0x62e000,%esi       # NV_PDISP_IHUB_COMMON_CAPA
...
3be536: c1 e9 1e                shr    $0x1e,%ecx           # [31:30] (NOT [17:16])
3be539: b8 20 00 00 00          mov    $0x20,%eax           # 32 bytes base
3be53e: d3 e0                   shl    %cl,%eax             # 32 << (capa >> 30)
```

### 4.2 IHUB Hidden Critical Watermarks & Latch (`_nv038805rm @ 0x003d6350`)
```text
3d6380: be 00 e0 62 00          mov    $0x62e000,%esi       # NV_PDISP_IHUB_COMMON_CAPA
3d639d: b9 78 20 61 00          mov    $0x612078,%ecx
...
3d6435: 41 bd 34 80 62 00       mov    $0x628034,%r13d      # NV_PDISP_IHUB_WINDOW_CRIT_WM
3d643b: 44 69 f8 80 2a 00 00    imul   $0x2a80,%eax,%r15d   # entries * 0x2a80
3d6445: 41 81 c7 8f 01 00 00    add    $0x18f,%r15d         # + 0x18f (399, ceiling div by 400)
3d644c: 4d 69 ff 1f 85 eb 51    imul   $0x51eb851f,%r15,%r15 # / 400 reciprocal
...
3d64a8: ba 00 00 00 60          mov    $0x60000000,%edx     # 0x628030 = 0x6000_0000
...
3d650b: ba 00 00 00 80          mov    $0x80000000,%edx
3d6510: be 18 e0 62 00          mov    $0x62e018,%esi       # NV_PDISP_IHUB_COMMON_FETCH_METER / latch
```

### 4.3 Display Instance Memory Load Order & Hash Encoding (`_nv025114rm`, `_nv037480rm`, `_nv037471rm`)
```text
# _nv025114rm @ 0x003ae6f0: INST_MEM0 written before INST_MEM1
3ae759: be 10 00 61 00          mov    $0x610010,%esi       # NV_PDISP_FE_INST_MEM0
...
3ae776: 48 c1 ea 10             shr    $0x10,%rdx           # pa >> 16
3ae77a: 81 e2 ff ff ff 7f       and    $0x7fffffff,%edx     # 47-bit PA field [30:0]
...
3ae78d: be 14 00 61 00          mov    $0x610014,%esi       # NV_PDISP_FE_INST_MEM1

# _nv037471rm @ 0x002ce470: 2-dword hash entry word1
2ce474: c1 e1 0e                shl    $0xe,%ecx            # inst_32b_idx << 14
2ce477: 81 e2 ff 3f 00 00       and    $0x3fff,%edx         # client[13:0]
2ce480: 81 e1 00 c0 ff 01       and    $0x1ffc000,%ecx      # idx[10:0] at [24:14]
2ce486: c1 e0 19                shl    $0x19,%eax           # chn_num << 25
2ce489: 09 d1                   or     %edx,%ecx
2ce48b: 09 c8                   or     %ecx,%eax
2ce48d: c3                      ret
```

### 4.4 Head Timing RM Interrupt Enable & `LAST_DATA` Bit 1 (`_nv041492rm @ 0x002ced80`)
```text
2ced9c: 8d 0c 85 80 1d 61 00    lea    0x611d80(,%rax,4),%ecx # RM_INTR_EN_HEAD_TIMING(h)
2ceda3: e8 00 00 00 00          call   ...                    # REG_RD32
2cedac: d1 e8                   shr    $1,%eax                # LAST_DATA is bit 1 (0x2), NOT bit 0
2cedae: 83 e0 01                and    $0x1,%eax
2cedb1: c3                      ret
```

### 4.5 VPLL `VPLL_CFG2[11]` All-Head Errata Clear (`_nv020857rm @ 0x00227590`)
```text
227650: 83 c3 01                add    $0x1,%ebx              # loop over all heads
227653: 41 39 df                cmp    %ebx,%r15d
227656: 74 45                   je     22769d
227662: 41 c1 e4 0b             shl    $0xb,%r12d             # head * 0x800
227669: 41 81 c4 4c 41 61 00    add    $0x61414c,%r12d        # VPLL_CFG2(head)
227673: e8 00 00 00 00          call   ...                    # REG_RD32
227678: f6 c4 08                test   $0x8,%ah               # bit 11 (0x0800) set?
22767b: 74 d3                   je     227650
22767d: 80 e4 f7                and    $0xf7,%ah              # clear bit 11 (& ~0x0800)
227693: e8 00 00 00 00          call   ...                    # REG_WR32
```

### 4.6 SOR Power-On Sequencer, `SOR_PLL0`, Lane 0↔2 Swap & Teardown (`_nv057056rm`, `_nv056929rm`, `_nv056975rm`, `_nv025748rm`)
```text
# _nv057056rm @ 0x003e9b40: SOR power-on sequencer
3e9b78: 41 8d b5 40 c0 61 00    lea    0x61c040(%r13),%esi    # SOR_SEQ_INST0 = 0x8000
3e9b8c: ba 00 80 00 00          mov    $0x8000,%edx
3e9ba5: 41 8d b5 60 c0 61 00    lea    0x61c060(%r13),%esi    # SOR_SEQ_INST8 = 0x28000
3e9bb9: ba 00 80 02 00          mov    $0x28000,%edx
3e9bbe: 45 8d bd 30 c0 61 00    lea    0x61c030(%r13),%r15d   # SOR_SEQ_CTL
3e9c17: 41 81 c5 04 c0 61 00    add    $0x61c004,%r13d        # SOR_PWR |= 0x80000001
3e9c5d: 81 ca 01 00 00 80       or     $0x80000001,%edx

# _nv056929rm @ 0x003ea190: SOR_PLL0 default analog bits
3ea1cc: 41 81 c7 0c c0 61 00    add    $0x61c00c,%r15d
3ea1f6: 25 ff f0 f0 f0          and    $0xf0f0f0ff,%eax
3ea1fb: 0d 00 03 05 05          or     $0x5050300,%eax

# _nv056975rm @ 0x003916d0: Lane 0 <-> Lane 2 byte swap in DRIVE_CURRENT/PREEMPHASIS
39175f: 8d b2 18 c1 61 00       lea    0x61c118(%rdx),%esi    # SOR_LANE_DRIVE_CURRENT
391781: 8d b2 20 c1 61 00       lea    0x61c120(%rdx),%esi    # SOR_LANE_PREEMPHASIS
391850: 80 7d 1f 00             cmpb   $0x0,0x1f(%rbp)        # lane 0 swap check
39185f: c1 e8 10                shr    $0x10,%eax             # swapped -> byte 2 (>> 16)

# _nv025748rm @ 0x00425aa0: SOR_DP_LINKCTL teardown mask
425bb8: 41 81 c4 0c c1 61 00    add    $0x61c10c,%r12d
425bce: 25 fa ff 00 bf          and    $0xbf00fffa,%eax
```

### 4.7 GV100 & TU104 DP AUX Register Banks & PMGR GPIO HPD (`_nv026153rm`, `_nv026154rm`, `_nv029948rm`)
```text
# _nv026153rm @ 0x009bd5e0: GV100 DP AUX (0xe4c0 + port*0x50)
9bd733: 8d 8b e0 e4 00 00       lea    0xe4e0(%rbx),%ecx      # DP_AUX_ADDR (+0x20)
9bd777: 8d 8b c0 e4 00 00       lea    0xe4c0(%rbx),%ecx      # DP_AUX_DATA_OUT_0 (+0x00)
9bd780: 44 8d bb e4 e4 00 00    lea    0xe4e4(%rbx),%r15d     # DP_AUX_CTRL (+0x24)
9bd822: 41 81 c8 00 00 00 80    or     $0x80000000,%r8d       # RESET = bit 31
9bd853: 8d 83 e8 e4 00 00       lea    0xe4e8(%rbx),%eax      # DP_AUX_STAT (+0x28)
9bd8bc: 0d 00 00 01 00          or     $0x10000,%eax          # TRANSACTREQ = bit 16

# _nv026154rm @ 0x009be780: TU104+ DP AUX (0xd930 + port*0x50)
9be954: 41 8d 8f 30 d9 00 00    lea    0xd930(%r15),%ecx      # DP_AUX_DATA_OUT_0
9be90b: 41 8d 87 50 d9 00 00    lea    0xd950(%r15),%eax      # DP_AUX_ADDR
9be9b3: 45 8d bf 54 d9 00 00    lea    0xd954(%r15),%r15d     # DP_AUX_CTRL
9bea3e: 8d 83 58 d9 00 00       lea    0xd958(%rbx),%eax      # DP_AUX_STAT

# _nv029948rm @ 0x009e87c0: PMGR GPIO HPD input read
9e88df: 42 8d 0c a5 10 d6 00 00 lea    0xd610(,%r12,4),%ecx   # NV_PMGR_GPIO_INPUT_CNTL(pin)
9e88fd: c1 e8 12                shr    $0x12,%eax             # HPD state = bit 18
```
