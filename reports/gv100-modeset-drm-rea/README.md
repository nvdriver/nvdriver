# Volta GV100 NvDisplay `v03_00` Modeset / DRM Scanout — Static REA Derivation Evidence

> **Evidence Category (`[D]` Static Disassembly Only):**
> All NvDisplay `v03_00` Core (`0xC37D`), Window (`0xC37E`), WindowImm (`0xC37B`), and
> CursorImm (`0xC37A`) pushbuffer method offsets, bitfield encodings, surface format LUT
> entries, BAR0 user-area offsets, and FE channel-status/teardown checks implemented in
> PR `#1331` (`kernel-open/nvidia-modeset/nvidia_rs_modeset.c`,
> `tests/modeset/test_volta_v0300_modeset_parity.py`, and
> `tests/vm/test_modeset_c67d_bounds.py`) were derived strictly from static disassembly
> (`readelf` / `objdump`) and `.rodata` inspection of stock NVIDIA R580 binaries and
> verified offline via compiled C method harnesses and source-conformance unit tests.
> - **No NVIDIA source code was copied**; all C and Python code is clean-room.
> - **Evidence categories are kept strictly separate (`[D]` static disassembly vs. `[O]`/`[T]`
>   observed live-silicon behavior):** **no live-silicon display scanout or hardware-parity
>   claims are made in PR `#1331`**. Live Quadro GV100 / TITAN V monitor scanout validation
>   remains gated behind physical-hardware bring-up on a display-equipped Volta card.

### Companion Stack REA Reports

| PR | Report | Scope |
|---|---|---|
| PR `#1317` (PR 9) | `reports/gv100-nvdisplay-v0300-rea/` | Core `v03_00` HAL registers, instmem/hash/ContextDMA, channels, VPLL + `VPLL_CFG2[11]` errata, IHUB watermarks, SOR/SF, DP AUX |
| PR `#1328` (PR 10) | `reports/gv100-dcb-i2c-rmapi-rea/` | VBIOS DCB 4.1 / CCB 4.1 / GPIO HPD, PMGR I2C, `display_fuse` admission boundary, NISO/SMMU sysmem, `RmBindContextDma` |
| PR `#1330` (PR 11) | `reports/gv100-nvdisplay-runtime-rea/` | Kernel display runtime, `SV1`/`SV2`/`SV3`, PDISP/PMGR IRQ routing, VRAM orphan pinning, module-level `nv_rs_retained_pbs` DMA reclaim owner |
| **PR `#1331` (PR 12, this report)** | **`reports/gv100-modeset-drm-rea/`** | **`nvidia_rs_modeset.c` / DRM scanout pushbuffer methods (`C37D`/`C37E`/`C37B`/`C37A`), WindowImm DMA, CursorImm PIO, CWE-862 display-control auth, combined RM + FE `CHNSTATUS` teardown** |

---

## 1. Binary Provenance

| Role | Binary | Size (bytes) | SHA-256 |
|------|--------|--------------|---------|
| **Canonical RM binary (R580.178.04)** | `nv-kernel.o_binary` (`stock-580.178.04`) | `112,677,456` | `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b` |
| **Canonical NVKMS binary (R580.178.04)** *(inside `NVIDIA-Linux-x86_64-580.178.04.run`)* | `nv-modeset-kernel.o_binary` (`580.178.04`) | `2,085,200` | `9a8640a8f49c88cfcc0773d728d6b2a28b877794c95ec63a5e950b2d8385a83d` |
| **Companion NVKMS binary (R580.196.07)** | `nv-modeset-kernel.o_binary` (`580.196.07`) | `2,085,232` | `c5fdd5e4f3baaafb969b302c4b89e5a0c2d8716a27834a390ea0e2efba4a2e35` |

### Cross-Version Symbol Equivalence (R580.178.04 ↔ R580.196.07)

All **13 / 13** `_nv*kms` functions cited in PR `#1331` and in §3.2 below — plus the
36-byte Window surface format LUT at `.rodata+0x276c0` — were diffed directly between
canonical R580.178.04 (`9a8640a8...`) and companion R580.196.07 (`c5fdd5e4...`):
- **13 / 13** have **identical symbol names, identical `.text` virtual addresses (`st_value`),
  identical byte sizes (`st_size`), and bit-for-bit identical `objdump -d` disassembly**.
- `.rodata+0x276c0` is at the exact same offset (`0x276c0`) with identical 36-byte content
  (`1ee9e9e8cfe6d122d5f9cac60000000000000000000000000000000000000000000000ca`).

---

## 2. Reproducible Automated Verification

Run the standalone stdlib-only verifier against canonical R580.178.04 `nv-kernel.o_binary`
(and automatically `nv-modeset-kernel.o_binary` when present, or explicitly via
`--modeset-binary`):

```sh
python3 reports/gv100-modeset-drm-rea/verify_modeset_drm_rea.py --require-binary
```

In offline CI environments without proprietary binaries on disk, the script exits `0` with
a `SKIP` notice unless `--require-binary` is passed:

```sh
python3 reports/gv100-modeset-drm-rea/verify_modeset_drm_rea.py --binary /nonexistent
```

It verifies:
1. Exact size (`112,677,456` bytes) and SHA-256 (`5269a23f...`) of canonical R580.178.04
   `nv-kernel.o_binary`, exact ELF `.text` VAs and sizes for all **10** RM display
   user-area / channel-number / `CHNSTATUS` / `INST_MEM0` symbols, disassembly immediates,
   and `.rodata` Volta display class IDs (`0xc370`, `0xc37d`, `0xc37e`, `0xc37b`, `0xc37a`).
2. When `nv-modeset-kernel.o_binary` (canonical R580.178.04 or bit-identical R580.196.07) is
   available: exact size and SHA-256, exact ELF `.text` VAs and sizes for all **13** `_nv*kms`
   Volta Core/Window/WindowImm/CursorImm/CRC symbols, disassembly immediates/bitmasks, and
   exact 36-byte `.rodata+0x276c0` Window format LUT bytes.

---

## 3. Complete Symbol-to-Method & Register Derivation Map (`[D]` R580.178.04)

### 3.1 Canonical R580.178.04 `nv-kernel.o_binary` (BAR0 User Areas, Channel IDs & FE Retirement)

| R580.178.04 Symbol | VA (`st_value`) | Size | Verified Registers / Constants (`[D]`) |
|---|---|---|---|
| `_nv040104rm` | `0x002c60a0` | `749` | Volta NvDisplay channel RM classes: `0xc37d` (Core), `0xc37e` (Window), `0xc37b` (WindowImm), `0xc37a` (CursorImm PIO); `0xc370` in `.rodata` |
| `_nv040094rm` | `0x002d1350` | `358` | `dispGetChannelNum_v03_00`: Core=`0`, Window(`w`)=`1+w` (`w <= 0x1f`), WindowImm(`w`)=`0x21+w` (`w <= 0x1f`), CursorImm(`h`)=`0x49+h` (`h <= 7`), invalid=`0x7f` |
| `_nv040100rm` | `0x002d1500` | `227` | `dispGetUserArea_v03_00`: `chn_num <= 0x50` → `((chn_num + 0x68f) << 12)` (Core `0x680000` size `0x10000`; Win `0x690000+w*0x1000`; **WinImm `0x6b0000+w*0x1000` = `disp_bar0 + 0x30000`**; CursorImm `0x6d8000+h*0x1000` = `disp_bar0 + 0x58000`; non-Core size `0x1000`) |
| `_nv040096rm` | `0x002d14c0` | `27` | `DispCapabilities` (`0xc373`) BAR0 window: `0x00640000`, size `0x1000` |
| `_nv040103rm` | `0x002d14e0` | `27` | `DispSfUser` (`0xc371`) BAR0 window: `0x006f0000`, size `0x1000` |
| `_nv023283rm` | `0x003ad7f0` | `134` | `NV_PDISP_FE_CHNSTATUS_*` offsets: Core `0x610630`, Win `0x610664 + w*4` (`w <= 0x1f`), WinImm `0x6106e4 + w*4` (`w <= 0x1f`), Cursor `0x610784 + h*4` (`h <= 7`) |
| `_nv025114rm` | `0x003ae6f0` | `341` | `NV_PDISP_FE_INST_MEM0` (`0x610010`, bit 3 `0x8` = `VALID`), `INST_MEM1` (`0x610014`, `(pa >> 16) & 0x7fffffff`), 64 KiB alignment (`0xffff`) |
| `_nv022650rm` | `0x003ab060` | `2358` | DMA channel connect (`CHNCTL = 0x13`) & Core `CHNSTATUS` `STATE` decode (`shr $0x10; and $0x1f`, `0 = DEALLOC`) |
| `_nv040163rm` | `0x002d1db0` | `533` | Channel teardown `CHNCTL` bases (`0x6104e0` Core, `0x6104e4` Win, `0x610564` WinImm, `0x610604` Cursor) & `TRASH_AND_ABORT` (`0x4010`) |
| `_nv023625rm` | `0x00421c90` | `1357` | Core (`0x610630`) & Window (`0x610664`) `CHNSTATUS` error flags (`0x800000`) |

### 3.2 Canonical R580.178.04 (and Bit-Identical R580.196.07) `nv-modeset-kernel.o_binary`

| R580 Symbol | VA (`st_value`) | Size | Channel / Class | Verified Method Encodings & Constants (`[D]`) |
|---|---|---|---|---|
| `_nv000365kms` | `0x00016940` | `805` | Core `0xC37D` | `WINDOW_FORMAT_USAGE_BOUNDS` (`0x1004 + w*0x80`, DMA header `\| 0x40000`): sets only bits in `[16:0]` (highest bit `0x10000`; **never sets reserved bit 17 `0x20000`**). Fixes `nvidia_rs_modeset.c` writing `0x0003ffff` on `0xC37D` → now emits `0x0e` (packed RGB 2/4/8 BPP). |
| `_nv002916kms` | `0x00016c80` | `1064` | Core `0xC37D` | `WINDOW_SET_WINDOW_SPECIFIC_USAGE_BOUNDS` / max scale (`0x100c + w*0x80`, DMA header `\| 0x40000`): emitted on `0xC37D` (previously skipped for `< 0xC57D` → now emits `0x04000400` 1.0× on `>= 0xC37D`). |
| `_nv000368kms` | `0x0001b070` | `1331` | Core `0xC37D`+ | `WINDOW_SET_WINDOW_USAGE_BOUNDS` (`0x1010 + w*0x80`): computes `((((width << 10) + 0x3bff) >> 10) + 8) & 0x7fff` = **`(width + 22) & 0x7fff`** into `[14:0]` (`MAX_PIXELS_FETCHED_PER_LINE`), OR'd with upper LUT/taps flags (previously left `[14:0] = 0` on `< 0xC67D`). |
| `_nv000370kms` | `0x0001b6c0` | `250` | Core `0xC37D` | Passes Volta window usage upper flags **`0x00120000`** (`mov $0x120000,%r8d`) to `_nv000368kms` and emits `HEAD_SET_USAGE_BOUNDS` (`0x2030 + h*0x400`, `shl $0xa`, cursor-256 `0x4` / `0x124`). |
| `_nv000371kms` | `0x0001b5b0` | `269` | Core `>= 0xC57D` | Passes Turing+ window usage upper flags **`0x10110000`** (`mov $0x10110000,%r8d`) to `_nv000368kms` and emits `HEAD_SET_USAGE_BOUNDS` (`0x2030 + h*0x400`, `0x1014` / `0x4014`). |
| `_nv000307kms` | `0x00024f50` | `1254` | Core `0xC37D` | Core cursor methods: `0x2088` (`SET_CONTEXT_DMA_CURSOR0`, 4-word `\| 0x100000`), **`0x2098` (`PRESENT_CONTROL_CURSOR = 0` MONO — fixes misnamed `STORAGE_CURSOR` macro)**, `0x209c` (`SET_CONTROL_CURSOR`), `0x20a0` (`SET_CONTROL_CURSOR_COMPOSITION`: `0x72ff` premul, `0x75ff` non-premul, `0x02ff` opaque). |
| `_nv000381kms` | `0x00027e40` | `458` | Core `0xC37D`+ | Per-head CRC32 notifier control (`0x2184 + h*stride` `HEAD_SET_CRC_CONTROL`, matching `NVDISP_HEAD_SET_CONTEXT_DMA_CRC` `0x0180` / `0x0184`). |
| `_nv000182kms` | `0x000215b0` | `2204` | Window `0xC37E` | `SET_PARAMS` (`0x4022c`, `.rodata+0x276c0` 36-byte LUT: **`[6] = 0xd1` (`A2B10G10R10`) vs. `[7] = 0x22` (`XRBIAS` signed extended range)**; `0x80000` `SWAP_UV`) and **`UPDATE` (`0x40200`) = `0x00000000`** (bit 0 is `RELEASE_ELV`, never tearing). Fixes unsigned DRM `XBGR2101010` on `0xC37E` from `0x22` → `0xd1` and fixes `WIN_UPDATE` from `tearing ? 1 : 0` → `0`. |
| `_nv000183kms` | `0x0001c7d0` | `2025` | Window `0xC37E` | `SET_PRESENT_CONTROL` (`0x40308`): **`or $0x10` (`BEGIN_MODE_IMMEDIATE` tearing)**, `[3:0]` `MIN_PRESENT_INTERVAL` (`0` for immediate, `1` for vsync-locked), `0x100` `TIMESTAMP_MODE`, `0x1000`/`0x2000` `STEREO_MODE`. Fixes `SET_CONTROL` hardcoded `0U` → `tearing ? 0x10 : 0x01`. |
| `_nv002910kms` | `0x00017440` | `336` | WindowImm `0xC37B` | **DMA pushbuffer** header `0x00040208` (`NVC37B_SET_POINT_OUT(0)`) with payload `((y & 0xffff) << 16) \| (x & 0xffff)` — proves `0xC37B` is a **DMA** channel, NOT PIO! Fixes `nv_rs_modeset_set_layer_position()` illegal `writel` PIO at wrong offset `+0x38000` → allocates `win_imm_pb[h]` + `NV_KMS_H_WIN_IMM_CH_BASE + h` and submits DMA pushbuffer via `nvdisp_win_imm_submit()` at `disp_bar0 + 0x30000 + h*0x1000`. |
| `_nv000611kms` | `0x0003f210` | `105` | CursorImm `0xC37A` | **PIO** cursor move on `CURS(h) = 0x6d8000 + h*0x1000`: packs `((y & 0xffff) << 16) \| (x & 0xffff)`, polls FREE via `_nv000856kms`, writes `0x208(%r14)` (`SET_CURSOR_HOT_SPOT_POINT_OUT`), polls FREE, writes `0` to `0x200(%r14)` (`UPDATE`). |
| `_nv000856kms` | `0x0003f140` | `136` | CursorImm `0xC37A` | PIO `FREE` register poll at `+0x008` (`mov 0x8(%rsi),%eax`, timeout `0x186a0` / `0x989680` µs). `nvidia_rs_modeset.c` hardens this to `free_raw != 0xffffffffU && (free_raw & 0x3fU) >= 2U` (6-bit `FREE[5:0]` + PCIe bus-loss fail-closed guard). |
| `_nv000738kms` | `0x0003f1d0` | `63` | CursorImm `0xC37A` | PIO `UPDATE` with `RELEASE_ELV = 1` (`movl $0x1,0x200(%rbx)`). |

### 3.3 `nvidia_rs_modeset.c` / `nvidia_rs_drm.c` Integration Audit (`[D]` + Code Audit)

1. **Zero `is_gsp_rm` gating on pre-GSP Volta (`display_present == 1`):** Confirmed neither
   `nvidia_rs_modeset.c` nor `nvidia_rs_drm.c` checks `is_gsp_rm` to skip channel allocation,
   Core/Window/WindowImm/CursorImm submission, DRM framebuffer registration, ContextDMA
   binding, vblank, or hotplug delivery.
2. **Volta Block Linear / Surface Metadata:** `nvidia_rs_drm.c` consumes
   `caps.generic_page_kind` (`0xFE` on Volta), `caps.page_kind_generation` (`0` on Volta),
   and `caps.sector_layout` (`1`) dynamically from `nv_rs_modeset_query_gpu_caps`, and
   `kms_hw_commit_head` encodes Volta `SET_STORAGE` (`0x0228`: `0x10` pitch vs. `log2_gobs & 0xf`
   block-linear) identically to `_nv000182kms`.
3. **Display-Control Authorization (CWE-862) & Cursor Cache Integrity:**
   - `nv_rs_modeset_set_layer_position()` enforces `nv_rs_modeset_can_flip_locked()` under the
     canonical lock hierarchy (`nv_rs_modeset_owner_lock -> f->lock -> nv_rs_kms_lock`) through
     `nvdisp_win_imm_submit()`, returning `-EPERM` for unauthorized callers.
   - `nv_rs_modeset_set_cursor_image()` clears `hw_cursor_handle_id` and `hw_cursor_w` on
     cursor disable and uses class-gated head stride (`0x800` on `>= 0xC97D`, `0x400` on Volta–Ada).
   - `kms_hw_commit_head()` pre-checks CursorImm PIO capacity before submitting Core/Window work
     and returns `-ETIMEDOUT` (never `-EBUSY`) if a post-submit cursor poll times out so DRM
     does not replay an already-submitted modeset/flip.
4. **Unified RM + FE `CHNSTATUS` + `FE_INST_MEM0` Deferred DMA Reclamation:**
   - Reuses PR `#1330`'s module-level `nv_rs_retained_pbs` / `nv_rs_retained_pb_work` /
     `kms_reap_retained_pbs()` reclaim owner directly (zero duplicate list/workqueue).
   - `kms_alloc_disp_dma_channel()` hands unconfirmed failed-alloc pushbuffers
     (`NV_RM_STATUS_STATE_IN_USE` / `NV_RM_STATUS_GPU_IS_LOST`) to `kms_retain_unconfirmed_pb()`.
   - `kms_close_device()` verifies RM retirement of non-Core handles first (`WIN_PB_{CTX,MEM}`
     and `WIN_IMM_PB_{CTX,MEM}` via shared `kms_rm_retire_pb_handles()`), then Core (`CORE_CH`,
     `CORE_PB_{CTX,MEM}`), then `crc_notifier_ctxdma` (`crc_busy[i]`), and requires BOTH RM
     retirement AND Volta FE `CHNSTATUS == DEALLOC` (`kms_v0300_chn_is_quiesced()`) before
     calling `nv_rs_modeset_dma_free()`, transferring any unconfirmed buffer (including
     `crc_busy[i]` with `needs_instmem_invalid = true`) to `nv_rs_retained_pbs`.

---

## 4. Verbatim Disassembly Excerpts (`[D]` R580.178.04)

### 4.1 User-Area BAR0 Base Formula (`nv-kernel.o_binary` `_nv040100rm @ 0x002d1500`)
```text
2d1541: 83 fa 50                cmp    $0x50,%edx              # assert chn_num <= 0x50
2d1546: 8d 82 8f 06 00 00       lea    0x68f(%rdx),%eax        # chn_num + 0x68f
2d154c: c1 e0 0c                shl    $0xc,%eax               # << 12 -> WinImm(0) = 0x6b0000
2d154f: 85 d2                   test   %edx,%edx
2d1551: ba 00 00 68 00          mov    $0x680000,%edx          # Core(0) = 0x680000
2d1556: 0f 44 c2                cmove  %edx,%eax
```

### 4.2 FE `CHNSTATUS` Register Offsets (`nv-kernel.o_binary` `_nv023283rm @ 0x003ad7f0`)
```text
3ad809: c7 01 30 06 61 00       movl   $0x610630,(%rcx)        # Core CHNSTATUS
3ad827: 8d 04 95 64 06 61 00    lea    0x610664(,%rdx,4),%eax  # Win(w) CHNSTATUS
3ad852: 8d 04 95 e4 06 61 00    lea    0x6106e4(,%rdx,4),%eax  # WinImm(w) CHNSTATUS
3ad86a: 8d 04 95 84 07 61 00    lea    0x610784(,%rdx,4),%eax  # CursorImm(h) CHNSTATUS
```

### 4.3 Core `0xC37D` Format & Usage Bounds (`nv-modeset-kernel.o_binary` `_nv000365kms`, `_nv000368kms`, `_nv000370kms`, `_nv000371kms`)
```text
# _nv000365kms @ 0x016940: WINDOW_FORMAT_USAGE_BOUNDS (0x1004 + w*0x80), max bit 16 (0x10000)
16b16:  0d 00 00 01 00          or     $0x10000,%eax
16b51:  c1 e2 07                shl    $0x7,%edx               # w * 0x80
16b54:  81 c2 04 10 00 00       add    $0x1004,%edx

# _nv000368kms @ 0x01b070: MAX_PIXELS_FETCHED_PER_LINE = (width + 22) & 0x7fff at 0x1010 + w*0x80
1b3ac:  41 0f b7 47 08          movzwl 0x8(%r15),%eax
1b3b1:  c1 e0 0a                shl    $0xa,%eax
1b3b4:  44 8d 80 ff 3b 00 00    lea    0x3bff(%rax),%r8d       # (width << 10) + 0x3bff
1b3c3:  41 c1 f8 0a             sar    $0xa,%r8d               # + 14
1b3c7:  41 83 c0 08             add    $0x8,%r8d               # + 8 -> width + 22
1b3cb:  41 81 e0 ff 7f 00 00    and    $0x7fff,%r8d
1b3d2:  44 0b 45 b4             or     -0x4c(%rbp),%r8d        # OR with upper flags
1b416:  41 81 c7 10 10 00 00    add    $0x1010,%r15d

# _nv000370kms (C37D) vs _nv000371kms (>= C57D)
1b6c8:  41 b8 00 00 12 00       mov    $0x120000,%r8d          # C37D upper usage bounds
1b5b5:  41 b8 00 00 11 10       mov    $0x10110000,%r8d        # >= C57D upper usage bounds
```

### 4.4 Window `0xC37E` Formats, Tearing & `UPDATE = 0` (`_nv000182kms`, `_nv000183kms`)
```text
# _nv000182kms @ 0x0215b0: SET_PARAMS (0x4022c) + .rodata+0x276c0 LUT ([6]=0xd1, [7]=0x22)
217b3:  c7 00 2c 02 04 00       movl   $0x4022c,(%rax)
217d3:  83 ff 23                cmp    $0x23,%edi
217da:  0f b6 92 00 00 00 00    movzbl 0x0(%rdx),%edx          # .rodata+0x276c0[fmt_idx]
217e7:  81 ca 00 00 08 00       or     $0x80000,%edx           # SWAP_UV
# _nv000182kms: NVC37E_UPDATE (0x40200) always emits 0 (bit 0 is RELEASE_ELV, never tearing)
21c57:  c7 00 00 02 04 00       movl   $0x40200,(%rax)
21c77:  c7 40 04 00 00 00 00    movl   $0x0,0x4(%rax)

# _nv000183kms @ 0x01c7d0: SET_PRESENT_CONTROL (0x40308) tearing bit 4 (0x10)
1c922:  c7 00 08 03 04 00       movl   $0x40308,(%rax)
1ce10:  41 83 cd 10             or     $0x10,%r13d             # BEGIN_MODE_IMMEDIATE
```

### 4.5 WindowImm `0xC37B` DMA Pushbuffer & CursorImm `0xC37A` PIO (`_nv002910kms`, `_nv000611kms`, `_nv000856kms`)
```text
# _nv002910kms @ 0x017440: NVC37B WindowImm emits DMA header 0x40208 (NOT PIO!)
174b8:  41 c1 e7 10             shl    $0x10,%r15d             # y << 16
174bc:  45 0f b7 c0             movzwl %r8w,%r8d               # x & 0xffff
174c0:  45 09 c7                or     %r8d,%r15d
174c3:  c7 00 08 02 04 00       movl   $0x40208,(%rax)         # DMA method header 0x0208
174e3:  44 89 78 04             mov    %r15d,0x4(%rax)

# _nv000611kms @ 0x03f210 + _nv000856kms @ 0x03f140: NVC37A CursorImm PIO
3f140:  8b 46 08                mov    0x8(%rsi),%eax          # NVC37A_FREE (+0x008)
3f24e:  e8 00 00 00 00          call   3f140 <_nv000856kms>
3f253:  45 89 a6 08 02 00 00    mov    %r12d,0x208(%r14)       # HOT_SPOT_POINT_OUT (+0x208)
3f260:  e8 00 00 00 00          call   3f140 <_nv000856kms>
3f265:  41 c7 86 00 02 00 00 00 movl   $0x0,0x200(%r14)        # UPDATE (+0x200) = 0
```

---

## 5. Accepted Fail-Closed Limits (Cross-Linked to `docs/v100-notes.md`)

The following intentional fail-closed boundaries apply to PR `#1331` and are also summarized
in [`docs/v100-notes.md`](../../docs/v100-notes.md):

1. **Primary-Layer-Only WindowImm Submission (`SET_LAYER_POSITION`):** Only layer `0` per
   head has an allocated Window (`0xC37E`) and WindowImm (`0xC37B`) channel; requests
   targeting overlay layers (`lmask & ~1u != 0`) fail closed with `-EINVAL`, unauthorized
   callers fail closed with `-EPERM`, and heads lacking a ready `win_imm_pb[h]` fail closed
   with `-ENODEV` (or `-EBUSY` if ring space cannot be reserved before any write).
2. **CursorImm PIO Capacity & Bus-Loss Guard:** `nvdisp_cursor_pio_has_room()` requires
   `free_raw != 0xffffffffU && (free_raw & 0x3fU) >= 2U`. Pre-submit starvation fails closed
   with `-EBUSY`; post-submit cursor poll timeouts after Core/Window kickoff return
   `-ETIMEDOUT` (never `-EBUSY`) so DRM atomic retry cannot duplicate an already-submitted flip.
3. **Unconfirmed DMA Retirement Pinned Safely:** During alloc rollback or `kms_close_device()`,
   any Core/Window/WindowImm pushbuffer or CRC notifier whose RM retirement returns
   `NV_ERR_STATE_IN_USE` (`0x63`) / `NV_ERR_GPU_IS_LOST` (`0x0f`) or whose Volta FE
   `CHNSTATUS` cannot confirm `DEALLOC` (plus `FE_INST_MEM0.VALID == 0` when `crc_busy[i]`
   is set) is never prematurely freed; it transfers to `nv_rs_retained_pbs` and stays pinned
   until hardware quiescence or PCI removal is confirmed (or stays intentionally pinned at
   module unload rather than risking DMA-to-freed-RAM).
4. **Offline-Verified Only (`[D]`):** No live physical Quadro GV100 / TITAN V display scanout
   has been executed yet under PR `#1331`; all parity claims are strictly `[D]` static
   disassembly plus offline compiled C/Python test verification.
