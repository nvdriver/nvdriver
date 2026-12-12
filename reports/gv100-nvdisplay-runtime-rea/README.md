# Volta GV100 NvDisplay `v03_00` Kernel Runtime — Static REA Derivation Evidence

> **Evidence Category Separation (`AGENTS.md §1`):**
> - **`[D]` Static Disassembly Only:** Every symbol VA, byte size, `.rodata`/`.rela.rodata`
>   `RMCTRL_ENTRY` record (`cmd`, `paramSize`, handler pointer), PRI register address,
>   channel state/exception bound, and bitmask documented here was derived directly from
>   canonical NVIDIA R580.178.04 `nv-kernel.o_binary` via `readelf` and `objdump`.
> - **`[O]` ABI Constants:** Standard VESA EDID 1.4 / CTA-861 HF-VSDB (`0xC45DD8`), HDMI 2.0
>   SCDC (`0x54` reg `0x20`), DP 1.4 DPCD (`0x100`–`0x106`), and Linux PCI/KMS ABI structures.
> - **`[T]` Offline Unit / Module Gate Verification:** Verified offline via Rust `cargo test`
>   (`nv-rs-core` + `nv-rs-abi`), parallel/serial `nv-rs-kernel` host unit tests
>   (`gv100_display::tests`, `ga10x_events::tests`, `modeset_ffi::tests`), EDU guest build,
>   and kernel module gate (`check_kernel_module.py`).
> - **No live-silicon display scanout claims are made in PR `#1330`.** Physical Quadro GV100 /
>   TITAN V scanout validation belongs to follow-up live-silicon testing after PR `#1331`.
> - **No NVIDIA source code was copied**; all Rust and C modules are clean-room implementations.

---

## 1. Binary Provenance & Cross-References

| Role | Artifact / Path | Size (bytes) | SHA-256 |
|------|-----------------|--------------|---------|
| **Canonical static binary (`[D]`)** | `nv-kernel.o_binary` (`stock-580.178.04`) | `112,677,456` | `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b` |
| **Prerequisite Layer 1 HAL REA (PR `#1317`)** | `reports/gv100-nvdisplay-v0300-rea/` | — | Core `v03_00` HAL (`dp_aux.rs`, `display_kms.rs`, `nvdisp_instmem.rs`, `nvdisp_v0300.rs`) |
| **Prerequisite Layer 2 DCB/I2C/RMAPI REA (PR `#1328`)** | `reports/gv100-dcb-i2c-rmapi-rea/` | — | VBIOS DCB 4.1 / CCB / PMGR I²C / display-fuse & RM object admission |

### Inline Symbol Audit (580.178.04 Normalization)

All `_nv*rm` symbol citations introduced across PR `#1330`'s kernel runtime files
(`gv100_display.rs`, `ga10x_events.rs`, `gsp_route.rs`, `modeset_ffi.rs`, `rmapi_engine.rs`,
`rmapi_node.rs`, `rmapi_node.c`, `nvidia_rs_modeset.c`) were audited against canonical
`580.178.04` `nv-kernel.o_binary`:
- Updated the 3 shifted `580.196.07` comment citations in `src/nvidia/kernel/gv100_display.rs`
  to canonical `580.178.04` IDs: `_nv022652rm` → **`_nv022650rm`** (channel lifecycle /
  Core-first ordering, 2 sites) and `_nv025333rm` → **`_nv025331rm`** (`DP_AUXCH_CTRL`
  `0x0073_1341`, 1 site).

---

## 2. Reproducible Automated Verification

Run the standalone stdlib-only verifier against canonical R580.178.04 `nv-kernel.o_binary`:

```sh
python3 reports/gv100-nvdisplay-runtime-rea/verify_nvdisplay_runtime_rea.py \
  --binary /path/to/stock-580.178.04/nv-kernel.o_binary \
  --require-binary
```

When the proprietary binary is absent (e.g. portable CI), running without `--require-binary`
exits `0` with a `SKIP:` notice.

With `--require-binary` on canonical `580.178.04`, it verifies:
1. Exact binary size (`112,677,456` bytes) and SHA-256 (`5269a23f...`).
2. **45 unique canonical `580.178.04` ELF `.text` symbols** (exact `st_value` and `st_size`).
3. **31 / 31 `.rodata` + `.rela.rodata` `RMCTRL_ENTRY` records** (`cmd`, `paramSize`, and
   exact relocated handler function pointer) for every display and ContextDMA RM control
   dispatched by `gv100_display.rs`.
4. **69 `objdump -d` instruction/register/offset checks** across channel teardown (`CHNSTATUS`,
   `FE_INST_MEM0.VALID`), exception channel bounds (`0..=80 = 0x50`), PDISP/PMGR IRQ servicing,
   and key RM control payload layouts.

---

## 3. Runtime Subsystem Derivation Map (`[D]` R580.178.04)

### 3.1 Channel Lifecycle, `CHNSTATUS == DEALLOC`, `FE_INST_MEM0.VALID`, and Exception Restart

Used by `gv100_display.rs` (channel alloc/teardown, exception restart retry) and
`kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`nv_rs_retained_pbs` quiescence reaper):

| 580.178.04 Symbol | VA (`st_value`) | Size | Verified Registers / Bounds (`[D]`) |
|---|---|---|---|
| `_nv022650rm` | `0x003ab060` | `2358` | Channel alloc, Core-first admission, `0xffff` alignment |
| `_nv040163rm` | `0x002d1db0` | `533` | `TRASH_AND_ABORT` (`0x4010`) on Core `0x6104e0`, Win `0x6104e4`, WinImm `0x610564`, Cursor `0x610604` |
| `_nv013936rm` | `0x002d1c60` | `121` | `CHNSTATUS` register resolver: Core `0x610630`, Win `0x610664 + w*4` (`<= 0x1f`), WinImm `0x6106e4 + w*4` (`<= 0x1f`), Cursor `0x610784 + h*4` (`<= 0x7`) |
| `_nv023283rm` | `0x003ad7f0` | `134` | `v03_00` `CHNSTATUS` register resolver (`0x610630`, `0x610664`, `0x6106e4`, `0x610784`) |
| `_nv025114rm` | `0x003ae6f0` | `341` | `FE_INST_MEM0` (`0x610010`: `0x9` VIDMEM\|VALID, `0xa` COH\|VALID) written before `FE_INST_MEM1` (`0x610014`, `(pa >> 16) & 0x7fffffff`) |
| `_nv025112rm` | `0x0034b8b0` | `277` | `FE_INST_MEM0` (`0x610010`) sets bit 3 `VALID` (`or $0x8, %edx`) |
| `_nv024463rm` | `0x003aaed0` | `346` | Channel exception register bounds `cmp $0x50, %r13d` (`0..=80`, covering CursorImm `73..76`), `0x611020`/`24`/`28 + chn*12` |
| `_nv023378rm` | `0x003ae8c0` | `126` | Channel exception clear & restart (`0x611020`, `0x611024`) |

### 3.2 PDISP & PMGR Interrupt Routing (`ga10x_events.rs`, `gsp_route.rs`, `gv100_display.rs`)

| 580.178.04 Symbol | VA (`st_value`) | Size | Verified Registers / Behavior (`[D]`) |
|---|---|---|---|
| `_nv037641rm` | `0x007a4db0` | `262` | PMC top-level interrupt leaf mapping (`NV_PMC_INTR(0)` bit 26 `PDISP`, bit 21 `PMGR`) |
| `_nv024677rm` | `0x003b07c0` | `919` | `FE_RM_INTR_DISPATCH` (`0x611ec0`), `RM_INTR_STAT_CTRL_DISP` (`0x611c30`), `RM_INTR_STAT_OR` (`0x611c34`) |
| `_nv023625rm` | `0x00421c90` | `1357` | Display error / exception / AWAKEN servicing (`0x612080`, `0x611848`, `0x611870`, `0x611874`, `0x610630`, `0x610664`) |
| `_nv041484rm` | `0x002d1800` | `163` | Head timing dispatch (`0x611ec0`) & `RM_INTR_STAT_HEAD_TIMING(h)` (`0x611c00 + h*4`) |
| `_nv041492rm` | `0x002ced80` | `50` | `RM_INTR_EN_HEAD_TIMING(h)` (`0x611d80 + h*4`), `LAST_DATA` = bit 1 (`shr $1; and $1`) |
| `_nv026401rm` | `0x009bbb90` | `757` | PMGR RM AUX HPD/IRQ (`0xdc60` W1C stat, `0xdc68` enable, `0xe4e8` bit 28 `0x10000000` `HPD_STATUS`) |

### 3.3 Complete `.rodata` RM Control Dispatch Table (`gv100_display.rs`)

All **31** RM controls intercepted for live Volta GV100 display engines were verified directly
from `.rodata` + `.rela.rodata` `RMCTRL_ENTRY` (32-byte records: `+0x00` handler reloc,
`+0x10` `cmd`, `+0x14` `paramSize`):

| RM Control ID | Name | `paramSize` | 580.178.04 Handler | VA (`st_value`) | Size |
|---|---|---:|---|---:|---:|
| `0x0073_0101` | `SYSTEM_GET_NUM_HEADS` | `0x002` | `_nv025608rm` | `0x0032ed30` | `443` |
| `0x0073_0102` | `SYSTEM_GET_SUPPORTED` | `0x00c` | `_nv025644rm` | `0x0032ef00` | `192` |
| `0x0073_0103` | `SYSTEM_GET_CONNECT_STATE` | `0x020` | `_nv025622rm` | `0x003042a0` | `400` |
| `0x0073_0104` | `SYSTEM_GET_ACTIVE` | `0x014` | `_nv025650rm` | `0x0032efd0` | `272` |
| `0x0073_0107` | `SYSTEM_GET_CAPS` | `0x00c` | `_nv025654rm` | `0x0032f0f0` | `194` |
| `0x0073_0108` | `SYSTEM_GET_HOTPLUG_CONFIG` | `0x010` | `_nv025610rm` | `0x0032f1c0` | `230` |
| `0x0073_010b` | `SYSTEM_GET_BOOT_DISPLAY_MASK` | `0x014` | `_nv025630rm` | `0x0032f410` | `179` |
| `0x0073_010c` | `SYSTEM_GET_HOTPLUG_UNPLUG_STATE` | `0x010` | `_nv025600rm` | `0x0032f4d0` | `294` |
| `0x0073_0116` | `SYSTEM_GET_CAPS_V2` | `0x00c` | `_nv025640rm` | `0x00304440` | `127` |
| `0x0073_011e` | `SYSTEM_GET_INTERNAL_DISPLAYS` | `0x008` | `_nv025606rm` | `0x0032f600` | `108` |
| `0x0073_0401` | `SYSTEM_GET_VBLANK_COUNTER` | `0x010` | `_nv025436rm` | `0x0032f2b0` | `336` |
| `0x0073_0240` | `SPECIFIC_GET_TYPE` | `0x00c` | `_nv025511rm` | `0x0032f680` | `227` |
| `0x0073_0245` | `SPECIFIC_GET_EDID_V2` | `0x810` | `_nv025485rm` | `0x0032f920` | `866` |
| `0x0073_0250` | `SPECIFIC_GET_CONNECTOR_DATA` | `0x048` | `_nv025483rm` | `0x00330180` | `595` |
| `0x0073_0273` | `SPECIFIC_SET_HDMI_ENABLE` | `0x00c` | `_nv025538rm` | `0x003303e0` | `204` |
| `0x0073_0287` | `SPECIFIC_GET_I2C_PORTID` | `0x008` | `_nv025477rm` | `0x00331300` | `221` |
| `0x0073_028a` | `SPECIFIC_OR_GET_INFO` | `0x014` | `_nv025507rm` | `0x00331dd0` | `227` |
| `0x0073_028b` | `SPECIFIC_GET_PCLK_LIMIT` | `0x038` | `_nv025526rm` | `0x00331cd0` | `243` |
| `0x0073_0295` | `SPECIFIC_SET_MONITOR_POWER` | `0x014` | `_nv025549rm` | `0x003356f0` | `630` |
| `0x0073_02ad` | `SPECIFIC_GET_ALL_HEAD_MASK` | `0x024` | `_nv025513rm` | `0x003313f0` | `93` |
| `0x0073_1140` | `DFP_GET_INFO` | `0x010` | `_nv025279rm` | `0x00331ec0` | `1121` |
| `0x0073_1152` | `DFP_ASSIGN_SOR` | `0x050` | `_nv025237rm` | `0x00330930` | `2488` |
| `0x0073_1341` | `DP_AUXCH_CTRL` | `0x030` | `_nv025331rm` | `0x00332650` | `467` |
| `0x0073_1343` | `DP_CTRL` | `0x01c` | `_nv025347rm` | `0x00332830` | `1811` |
| `0x0073_1362` | `DP_GET_CAPS` | `0x054` | `_nv025343rm` | `0x003340d0` | `691` |
| `0x0073_1369` | `DP_SET_LANE_DATA` / config | `0x03c` | `_nv025359rm` | `0x00334830` | `492` |
| `0x0073_136c` | `DP_SINGLE_HEAD_MULTI_STREAM_MODE` | `0x01c` | `_nv025339rm` | `0x00334ee0` | `276` |
| `0x5070_0457` | `NV5070_CTRL_CMD_SET_SOR_FLUSH_MODE` | `0x014` | `_nv026062rm` | `0x0032e970` | `163` |
| `0xc370_0104` | `NVC370_CTRL_CMD_IDLE_CHANNEL` | `0x014` | `_nv047008rm` | `0x00348470` | `508` |
| `0x0002_0102` | `NV0002_CTRL_CMD_BIND_CONTEXTDMA` | `0x004` | `_nv021739rm` | `0x004cb6f0` | `194` |
| `0x0002_0103` | `NV0002_CTRL_CMD_UNBIND_CONTEXTDMA` | `0x004` | `_nv021740rm` | `0x004cb7c0` | `125` |

---

## 4. Verbatim Disassembly Excerpts (`[D]` R580.178.04 `nv-kernel.o_binary`)

### 4.1 `CHNSTATUS` Register Strides (`_nv013936rm @ 0x002d1c60`)
```text
2d1c70: c7 02 30 06 61 00       movl   $0x610630,(%rdx)        # Core CHNSTATUS
...
2d1c87: 83 fe 1f                cmp    $0x1f,%esi              # Window inst <= 31
2d1c8c: 8d 0c b5 64 06 61 00    lea    0x610664(,%rsi,4),%ecx  # Window CHNSTATUS(w)
...
2d1cb2: 83 fe 07                cmp    $0x7,%esi               # Cursor inst <= 7
2d1cb7: 8d 0c b5 84 07 61 00    lea    0x610784(,%rsi,4),%ecx  # Cursor CHNSTATUS(h)
...
2d1cca: 83 fe 1f                cmp    $0x1f,%esi              # WinImm inst <= 31
2d1ccf: 8d 0c b5 e4 06 61 00    lea    0x6106e4(,%rsi,4),%ecx  # WinImm CHNSTATUS(w)
```

### 4.2 Exception Channel Index Limit `0..=80` (`_nv024463rm @ 0x003aaed0`)
```text
3aaeed: 41 83 fd 50             cmp    $0x50,%r13d             # chn <= 80 (covers CursorImm 73..76)
3aaef1: 0f 87 f1 00 00 00       ja     3aafe8                  # NV_ERR_INVALID_ARGUMENT
...
3aaf15: 43 8d 44 6d 00          lea    0x0(%r13,%r13,2),%eax   # chn * 3
3aaf2a: 8d 04 85 20 10 61 00    lea    0x611020(,%rax,4),%eax  # FE_EXCEPT(chn) = 0x611020 + chn*12
3aaf42: 8d 88 24 10 61 00       lea    0x611024(%rax),%ecx     # FE_EXCEPTARG(chn)
3aaf48: 05 28 10 61 00          add    $0x611028,%eax          # FE_EXCEPTERR(chn)
```

### 4.3 `FE_INST_MEM0` `VALID` Bit 3 & Load Order (`_nv025114rm @ 0x003ae6f0`)
```text
3ae734: ba 09 00 00 00          mov    $0x9,%edx               # TARGET=VIDMEM(1) | VALID(8)
3ae759: be 10 00 61 00          mov    $0x610010,%esi          # NV_PDISP_FE_INST_MEM0
...
3ae776: 48 c1 ea 10             shr    $0x10,%rdx              # pa >> 16 (64 KiB aligned)
3ae77a: 81 e2 ff ff ff 7f       and    $0x7fffffff,%edx
3ae78d: be 14 00 61 00          mov    $0x610014,%esi          # NV_PDISP_FE_INST_MEM1
```

### 4.4 `NV0073_CTRL_CMD_DP_AUXCH_CTRL` Layout (`_nv025331rm @ 0x00332650`, 48 B)
```text
332666: 83 7e 24 0f             cmpl   $0xf,0x24(%rsi)         # size (len - 1) <= 15
3326a8: 8b 73 04                mov    0x4(%rbx),%esi          # +0x04 displayId
3326e5: 44 8b 43 0c             mov    0xc(%rbx),%r8d          # +0x0c cmd
3326e9: 44 8b 4b 10             mov    0x10(%rbx),%r9d         # +0x10 addr
3326ed: 4c 8d 53 28             lea    0x28(%rbx),%r10         # +0x28 replyType
3326f5: 0f b6 4b 08             movzbl 0x8(%rbx),%ecx          # +0x08 bAddrOnly
332700: 48 8d 43 14             lea    0x14(%rbx),%rax         # +0x14 data[16]
3327f3: 89 53 2c                mov    %edx,0x2c(%rbx)         # +0x2c retryTimeMs
```

### 4.5 `NVC370_CTRL_CMD_IDLE_CHANNEL` (`_nv047008rm @ 0x00348470`, 20 B)
```text
348490: 8b 76 04                mov    0x4(%rsi),%esi          # +0x04 channelClass
348497: c7 45 08 14 00 00 00    movl   $0x14,0x8(%rbp)         # 20-byte param contract
3484c5: 8b 4b 08                mov    0x8(%rbx),%ecx          # +0x08 channelInstance
34852b: 4c 8d 43 0c             lea    0xc(%rbx),%r8           # +0x0c desiredChannelStateMask
3485a0: c7 43 10 01 00 00 00    movl   $0x1,0x10(%rbx)         # +0x10 channelState bitfield
```

---

## 5. Accepted Fail-Closed Limits

See [docs/v100-notes.md](../../docs/v100-notes.md#volta-gv100-display-kernel-runtime--accepted-fail-closed-boundaries)
for the complete operational summary of PR `#1330`'s fail-closed boundaries:
- Unretired channel/hash DMA backing (`0x63` `NV_ERR_STATE_IN_USE`) transfers to the
  module-level `nv_rs_retained_pbs` owner (coherent pushbuffers / CRC notifier) or Rust's
  extent-checked display-orphan table (VRAM tokens) and is freed only once `CHNSTATUS == DEALLOC`
  (+ `FE_INST_MEM0.VALID == 0` for busy hash entries) or PCI disable/removal confirms quiescence.
- Engine-wide non-Core-before-Core teardown invariant: no Core channel is deallocated while any
  active or `pending_dealloc` non-Core channel remains tracked on any client.
- Separate PDISP and PMGR consecutive-fault containment budgets (8 faults → mask off offending
  PMC source; PDISP mask-off clears `disp_armed` and fails closed on new listener registration).
- Bounded exception-restart retries (`MAX_SV_RETRIES` across channels `0..=80` without
  re-clearing `EVT_STAT`), keeping `TIMEOUT` distinct as submitted-but-unconfirmed.
- Late PMC display-enable arming failure rolls back display initialization via `rollback_failed_init`
  and keeps `display_runtime_ready` fail-closed.
- `NV0073_CTRL_CMD_DP_SINGLE_HEAD_MULTI_STREAM_MODE` (`0x0073_136c`) returns `NV_ERR_NOT_SUPPORTED`
  (single-stream DP 1.4 SST only).
- Post-unlock GV100 AWAKEN KCB cancellation synchronization (`gv100_wait_cancelled_kcbs`) waits
  strictly outside `nv_rs_rmapi_lock` and `nv_rs_rm_api_lock`, with thread-ID reentrancy protection.
