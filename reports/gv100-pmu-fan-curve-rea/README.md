# GV100 PMU `RM_PMU_UNIT_FAN` Closed-Loop Active Blower Curve — Stock `580.178.04` REA Derivation

Static disassembly (`[D]`) derivation for PR `#1315` (`gv100/pr6-pmu-active-fan-curve`), establishing exact PMU super-surface layout, RPC wire protocol, dual-slope IIR math, validation invariants, and startup/teardown lifecycle parity against NVIDIA proprietary driver **`580.178.04`** (`nv-kernel.o_binary`) for closed-loop active blower control on Volta `GV100` active-fan SKUs (Quadro GV100 `10de:1dba`, TITAN V `10de:1d81`) while keeping passive datacenter SKUs (Tesla V100 `10de:1db1/1db4/1db5/1db6/1db8/1df6`) untouched.

This report builds directly on and cross-references:
- [`reports/gv100-fan-cooler-rea/README.md`](../gv100-fan-cooler-rea/README.md) (PR `#1271`): BAR0 `SCI_FAN` / `THERM_PWM` / `PMGR_FAN` / `NV_THERM_FAN_TACH` registers, DCB GPIO routing (`_nv051586rm`, `_nv030016rm`, `_nv027034rm`), VBIOS Fan Cooler Table 1.0 (`_nv013029rm`) & Fan Policy Table 1.0 (`_nv013030rm`) parsers, `OBJFAN` activation gate (`_nv027163rm`), and RM Fan 2.0/3.0 controls (`0x2080_852e..0x2080_c535`).
- [`reports/gv100-pmu-volt-boost-rea/README.md`](../gv100-pmu-volt-boost-rea/README.md) (PR `#1313`): PMU super-surface PERF/PMGR group uploads (`GROUPS[0..9]`), `PMGR_LOAD` / `PMGR_GPIO_INIT_CFG` / `THERM_DEVICE` / `THERM_CHANNEL` prerequisites, shared-FBQ transport latching, and `PWR_CHANNEL` vs `PWR_DEVICE` tables.

---

## Provenance & Evidence Categories

| Field | Value |
|---|---|
| Reference driver | NVIDIA Linux proprietary `580.178.04` |
| Inspected binary | `nv-kernel.o_binary` (ELF 64-bit LSB relocatable, x86-64) |
| File size | `112,677,456` bytes |
| SHA-256 | `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b` |
| `.text` section | `shndx=1`, ELF VA `0x0`, file offset `0x40`, size `0xe7e864` |
| Verifier script | [`verify_pmu_fan_curve_rea.py`](verify_pmu_fan_curve_rea.py) (`python3 reports/gv100-pmu-fan-curve-rea/verify_pmu_fan_curve_rea.py --require-binary`) |

**Strict evidence separation (`AGENTS.md §1.3`):**
- **`[D]` (Static disassembly / ELF table inspection):** Every symbol name, `.text` VA, size, PMU unit/function/class ID, super-surface offset/size, struct field offset, fixed-point slope/hold-time formula, and sanity invariant in Sections 1–5 was extracted directly from stock `580.178.04` `nv-kernel.o_binary` (`5269a23f...`) using `readelf` and `objdump`.
- **`[O]` (Previously recorded stock 580 BAR0/BAR2 super-surface layouts & mmiotrace):** Cross-referenced super-surface ordering and prerequisite sequencing already checked into this repository (`src/nvidia/src/gpu/gv100_pmu_tables.rs`, `reports/gv100-pmu-volt-boost-rea/README.md`).
- **`[T]` (Clean-room Rust implementation, offline unit tests, EDU guest build, and `nvidia_rs.ko` module/codegen gate):** Offline validation of `src/nvidia/src/gpu/fan_cooler.rs`, `src/nvidia/kernel/pmu_bringup.rs`, `src/nvidia/src/gpu/gv100_pmu_tables.rs`, and `src/nvidia/src/gpu/gv100_pmu_tables_tests.rs` on this branch; **no new bare-metal hardware execution is claimed in this report.**

---

## 1. `RM_PMU_UNIT_FAN` (`0x12`) RPC Protocol & Lifecycle `[D]`

> **Unit ID confirmation `[D]`:** In stock `580.178.04`, the PMU Fan task unit ID is **`0x12`** (`RM_PMU_UNIT_FAN`), verified identically across `fanPmuRpcLoad` (`_nv013281rm:45d7f1: mov $0x1200,%eax`), `fanCoolersStateInit` (`_nv027043rm:4631cb: movb $0x12,0xa0(%r12)`), and `fanPoliciesStateInit` (`_nv027079rm:467ea6: movb $0x12,0xa0(%r13)`).

### 1.1 Summary Table `[D]`

| Symbol | `.text` VA | Size | Role | Verified immediates & call sequence |
|---|---:|---:|---|---|
| `_nv013281rm` | `0x0045d7c0` | `0x00aa` | `fanPmuRpcLoad` | Builds 20-byte (`0x14`) `RM_PMU_RPC_STRUCT_FAN_LOAD` RPC: `unit = 0x12` (`mov $0x1200,%eax; mov %ax,0x0(%rbp)`), `func = 0x01` (`movb $0x1,0x2(%rbp)`), `bLoad` at `+0x10` (`mov %bl,0x10(%rbp)`), `scratch = 0` (`xor %r9d,%r9d`), executes synchronously via `_nv052461rm`. |
| `_nv027073rm` | `0x0045d920` | `0x0344` | `fanPmuPrereqLoad` | Uploads `FAN_COOLER` `BOARDOBJGRP` (`+0xbe0`, `vtable+0xd8`), then `FAN_POLICY` `BOARDOBJGRP` (`+0x1138`, `vtable+0xd8`), optional `FAN_ARBITER` (`+0x1680`), then invokes `_nv013281rm(pGpu, 1)` (`mov $0x1,%esi; call _nv013281rm`). |
| `_nv027074rm` | `0x0045dc70` | `0x0825` | `fanPmuPrereqUnload` | Invokes `_nv013281rm(pGpu, 0)` (`xor %esi,%esi; call _nv013281rm`) **first** to disarm the PMU fan controller before tearing down `FAN_COOLER`/`FAN_POLICY`/`FAN_ARBITER` groups and detaching PMU. |
| `_nv017931rm` | `0x00942860` | `0x0036` | `boardObjGrpPmuInitHandle` | Records `cmd = 0` (`CMD_SET`), `scratchSize = max(hdrSize, entrySize)` (`cmp %cx,%r8w; cmovb %ecx,%r8d`), `fbOffset` (`+0x04`), `fbSize` (`+0x08`), and `rpcFuncId = 0x00` (`RM_PMU_RPC_ID_FAN_BOARD_OBJ_GRP_CMD`). |

### 1.2 Verbatim `objdump -d` Excerpts `[D]`

#### `_nv013281rm` (`0x0045d7c0`): `RM_PMU_RPC_ID_FAN_LOAD` wire packet
```asm
  45d7e9: mov    %bl,0x10(%rbp)          ; rpc.bLoad = bLoad (1 = load, 0 = unload)
  45d7f1: mov    $0x1200,%eax            ; byte 0 = 0x00 (flags), byte 1 = 0x12 (RM_PMU_UNIT_FAN)
  45d7fc: mov    %ax,0x0(%rbp)
  45d804: mov    $0x14,%ecx              ; rpcSize = 0x14 (20 bytes)
  45d809: xor    %r9d,%r9d               ; scratchSize = 0
  45d814: movb   $0x1,0x2(%rbp)          ; byte 2 = 0x01 (RM_PMU_RPC_ID_FAN_LOAD)
  45d824: call   _nv052461rm             ; pmuRpcExecuteSync
```

#### `_nv027073rm` (`0x0045d920`) & `_nv027074rm` (`0x0045dc70`): Load/Unload ordering
```asm
; _nv027073rm: FAN_COOLER (+0xbe0) -> FAN_POLICY (+0x1138) -> FAN_LOAD(1)
  45d94c: cmpb   $0x0,0xbe0(%rbx)        ; FAN_COOLER group present?
  45d98f: mov    0xd8(%rsi),%rax         ; pmuInitHandle (BOARDOBJGRP_SET)
  ...
  45d9a9: cmpb   $0x0,0x1138(%rbx)       ; FAN_POLICY group present?
  45d9ec: mov    0xd8(%rsi),%rax         ; pmuInitHandle (BOARDOBJGRP_SET)
  ...
  45da34: mov    $0x1,%esi               ; bLoad = 1
  45da3c: call   45d7c0 <_nv013281rm>    ; RM_PMU_RPC_ID_FAN_LOAD(1)

; _nv027074rm: FAN_LOAD(0) BEFORE group deinit / PMU DETACH
  45dcb9: xor    %esi,%esi               ; bLoad = 0
  45dcbe: call   45d7c0 <_nv013281rm>    ; RM_PMU_RPC_ID_FAN_LOAD(0)
```

---

## 2. Super-Surface Regions & `BOARDOBJGRP_E32` Headers `[D]`

| Group | Init Symbol | `.text` VA | `unitId` | `classId` | `rpcFuncId` | Super-Surface Offset | Region Size | Header Size | Entry Size / Scratch | `hdr+0x0c` (`_nv013262rm` / `_nv013292rm`) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `FAN_COOLER` | `_nv027043rm` | `0x00462ab0` | `0x12` | `0x16` | `0x00` | `0x010650` | `0x0a10` | `0x10` | `0x50` (80 B) | `0x01` (VBIOS Fan Cooler Table 1.0 version) |
| `FAN_POLICY` | `_nv027079rm` | `0x00467830` | `0x12` | `0x17` | `0x00` | `0x011060` | `0x0e10` | `0x10` | `0x70` (112 B) | `0x01` (VBIOS Fan Policy Table 1.0 version) |

```asm
; _nv027043rm (0x4631c0..0x4631f3): FAN_COOLER super-surface configuration
  4631c0: mov    $0x10,%ecx              ; hdrSize = 0x10
  4631cb: movb   $0x12,0xa0(%r12)        ; unitId = 0x12 (RM_PMU_UNIT_FAN)
  4631d4: mov    $0x50,%r8d              ; entrySize = 0x50 (80 B) -> scratch = 0x50
  4631e2: mov    $0xa10,%r9d             ; fbSize = 0x0a10 (0x10 + 32 * 0x50)
  4631e8: movb   $0x16,0x3(%rax)         ; classId = 0x16 (FAN_COOLER)
  4631ec: push   $0x0                    ; rpcFuncId = 0x00 (BOARD_OBJ_GRP_CMD)
  4631ee: push   $0x10650                ; fbOffset = 0x010650
  4631f3: call   _nv017931rm

; _nv027079rm (0x467e9b..0x467ec5): FAN_POLICY super-surface configuration
  467e9b: mov    $0x10,%ecx              ; hdrSize = 0x10
  467ea0: mov    $0x70,%r8d              ; entrySize = 0x70 (112 B) -> scratch = 0x70
  467ea6: movb   $0x12,0xa0(%r13)        ; unitId = 0x12 (RM_PMU_UNIT_FAN)
  467eae: mov    $0xe10,%r9d             ; fbSize = 0x0e10 (0x10 + 32 * 0x70)
  467eba: movb   $0x17,0x3(%rax)         ; classId = 0x17 (FAN_POLICY)
  467ebe: push   $0x0                    ; rpcFuncId = 0x00 (BOARD_OBJ_GRP_CMD)
  467ec0: push   $0x11060                ; fbOffset = 0x011060
  467ec5: call   _nv017931rm
```

Header version byte `0x0c` is written by `_nv013262rm` (`0x00462940`, `46297c: mov %al,0xc(%rbx)`) for `FAN_COOLER` and `_nv013292rm` (`0x00467420`, `46745c: mov %al,0xc(%rbx)`) for `FAN_POLICY` after `_nv017934rm` (`0x00941620`) populates the `BOARDOBJGRP_E32` header.

---

## 3. `FAN_COOLER` `0x50`-Byte Entry Packing & Sanity Checks `[D]`

### 3.1 `pmuDataInit` Hierarchy (`_nv018080rm` -> `_nv027017rm` -> `_nv027018rm` -> `_nv013266rm`) `[D]`

| Entry Offset | Size | Field | Derived From (`580.178.04` Symbol & VA) |
|---:|---:|---|---|
| `+0x00` | `1` | `type` (`1` = `ACTIVE_PWM`, `2` = `ACTIVE_PWM_TACH_CORR`) | `_nv018080rm` (`0x00940320`, `94033f: mov %al,(%rdx)`) |
| `+0x06` | `1` | `bTachSupported` | `_nv027017rm` (`0x00464f70`, `464fb2: mov %dl,0x6(%rbx)`) |
| `+0x07` | `1` | `tachRate` | `_nv027017rm` (`464fbe: mov %dl,0x7(%rbx)`) |
| `+0x08` | `1` | `tachPin` (DCB physical pin) | `_nv027017rm` (`464fca: mov %dl,0x8(%rbx)`) |
| `+0x0c` | `4` | `rpmMin` | `_nv027017rm` (`464fd5: mov %edx,0xc(%rbx)`) |
| `+0x10` | `4` | `rpmMax` | `_nv027017rm` (`464fe0: mov %edx,0x10(%rbx)`) |
| `+0x14` | `4` | `pwmMin` (`UFXP16.16`) | `_nv027018rm` (`0x00465ec0`, `465f08: mov %edx,0x14(%rbx)`) |
| `+0x18` | `4` | `pwmMax` (`UFXP16.16`) | `_nv027018rm` (`465f12: mov %edx,0x18(%rbx)`) |
| `+0x1c` | `4` | `period` (`rawPeriod = clk_hz / freq_hz`) | `_nv027018rm` (`465f32: mov %edx,0x1c(%rbx)`) |
| `+0x20` | `4` | `maxFanEvtMask` (`NV_THERM_MAXFAN_STATUS` `0x204b0`) | `_nv027018rm` (`465f3c: mov %edx,0x20(%rbx)`) |
| `+0x24` | `4` | `maxFanPwm` (`UFXP16.16`) | `_nv027018rm` (`465f46: mov %edx,0x24(%rbx)`) |
| `+0x28` | `4` | `maxFanMinHoldTimens` = `(ms * 1_000_000) >> 10` | `_nv027018rm` (`465f51..465f5c: imul $0xf4240; shr $0xa`) |
| `+0x2c` | `4` | `pwmSim` (`0` in auto) | `_nv027018rm` (`465f7b: mov %edx,0x2c(%rbx)`) |
| `+0x30` | `4` | `pwmSource` (`RM_PMU_PMGR_PWM_SOURCE_*`) | `_nv027018rm` (`465f1d: mov %edx,0x30(%rbx)`) |
| `+0x34` | `1` | `bPwmInverted` | `_nv027018rm` (`465f28: mov %dl,0x34(%rbx)`) |
| `+0x35` | `1` | `bPwmSimActive` (`0` in auto) | `_nv027018rm` (`465f71: mov %dl,0x35(%rbx)`) |
| `+0x38` | `4` | `propGain` (`SFXP16.16`, type `2` only) | `_nv013266rm` (`0x00466920`, `466976: mov %edx,0x38(%rbx)`) |
| `+0x3c` | `4` | `pwmFloorLimitOffset` (`SFXP16.16`, type `2` only) | `_nv013266rm` (`466980: mov %edx,0x3c(%rbx)`) |
| `+0x40` | `1` | `bRpmSimActive` (`0` in auto) | `_nv013266rm` (`466995: mov %dl,0x40(%rbx)`) |
| `+0x44` | `4` | `rpmSim` (`0` in auto) | `_nv013266rm` (`46699f: mov %edx,0x44(%rbx)`) |

### 3.2 `FAN_COOLER` Sanity Checks & `maxFan` Source Mask `[D]`

- **`_nv027030rm` (`0x00464a30`, `fanCoolerSanityCheck_ACTIVE`):** Rejects `rpmMin > rpmMax`, rejects `bTachSupported && (rpmMax == 0 || tachRate == 0)`, and rejects `!bTachSupported && rpmMax != 0` (returning `0x40` `NV_ERR_INVALID_STATE`).
- **`_nv027031rm` (`0x004652e0`, `fanCoolerSanityCheck_ACTIVE_PWM`):** Rejects `pwmMin > pwmMax`, `pwmMax > 0x10000`, `scaling != 0x1000`, `offset != 0`, `freq_hz == 0`; when `maxFanMinHoldTimems != 0` requires `maxFanPwm != 0`, `maxFanPwm <= pwmMax`, `maxFanEvtMask != 0`, and checks `pwmSource` against bitmask **`0x3c08`** (`4653b1: mov $0x3c08,%edx; bt %rax,%rdx` -> bit `3` `THERM_PWM` and bits `10..13` `SCI_FAN_0..3`).
- **`_nv013272rm` (`0x00466470`, `fanCoolerSanityCheck_ACTIVE_PWM_TACH_CORR`):** Calls `_nv027031rm`, then requires `bTachSupported != 0` (`46649e`) and `propGain != 0` (`4664ab`).
- **`_nv027035rm` (`0x004656e0`, `fanCoolerStateInit_ACTIVE_PWM`):** Resolves `pwmSource` via `_nv051580rm` (which invokes GV100 HAL `_nv051586rm`), polarity via `_nv030016rm`, raw PWM period via `_nv051645rm` (`(clk_khz * 1000) / freq_hz` using `_nv051644rm` / `_nv051343rm`: `27 MHz` XTAL for `SCI_FAN`, `108 MHz` for `THERM_PWM`/`PMGR_*`), and `maxFanEvtMask` via `NV_THERM_MAXFAN_STATUS` (`0x204b0`, `_nv059084rm`).

---

## 4. `FAN_POLICY` `0x70`-Byte `IIR_TJ_FIXED_DUAL_SLOPE_PWM` Packing, Slopes & Sanity Checks `[D]`

### 4.1 `pmuDataInit` Hierarchy (`_nv027092rm` -> `_nv027093rm` -> `_nv013296rm` -> `_nv027098rm`) `[D]`

`_nv013296rm` (`0x0046ac50`) calls `_nv027093rm` (`0x00468af0`, which calls `_nv027092rm` `0x00467600` -> `_nv018080rm` `0x00940320`), then invokes `_nv027098rm` (`0x00469ed0`) with `dst = entry + 0x0c` (`46ac92: lea 0xc(%rbx),%rcx`). Every offset below is relative to the `0x70`-byte super-surface entry:

| Entry Offset | Size | Field | Derived From (`580.178.04` Symbol & VA) |
|---:|---:|---|---|
| `+0x00` | `1` | `type` (`1` = `IIR_TJ_FIXED_DUAL_SLOPE_PWM`) | `_nv018080rm` (`94033f: mov %al,(%rdx)`) |
| `+0x05` | `1` | `thermChIdx` (`THERM_CHANNEL` slot index) | `_nv027092rm` (`46763e: mov %dl,0x5(%rbx)`) |
| `+0x06` | `1` | `coolerIdx` (`FAN_COOLER` slot index) | `_nv027093rm` (`468b34: mov %al,0x6(%rbx)`) |
| `+0x08` | `2` | `samplingPeriodms` (must be `!= 0`) | `_nv027093rm` (`468b3f: mov %ax,0x8(%rbx)`) |
| `+0x0d` | `1` | `bUsePwm` (`0x0c + 0x01`) | `_nv027098rm` (`469f0c: mov %al,0x1(%rbx)`) |
| `+0x10..+0x1b` | `12` | `iirGainMin`, `iirGainMax`, `iirGainShortTerm` (`0x0c + 0x04..0x0c`) | `_nv027098rm` (`469f0f..469f24`) |
| `+0x1c..+0x1d` | `2` | `iirFilterPower`, `iirLongTermSamplingRatio` (`0x0c + 0x10..0x11`) | `_nv027098rm` (`469f27..469f36`) |
| `+0x20..+0x27` | `8` | `iirFilterWidthUpper` (from VBIOS `d2[31:16] << 3`), `iirFilterWidthLower` (from `d2[15:0] << 3`) | `_nv013030rm` -> `_nv027098rm` (`469f39..469f46`) |
| `+0x28..+0x33` | `12` | Mid-point `(curve_tj[1], curve_pwm[1], curve_rpm[1])` (`0x0c + 0x1c..0x24`) | `_nv027098rm` (`469f49..469f5e`) |
| `+0x34..+0x43` | `16` | Dual slopes `(slope0_pwm, slope0_rpm, slope1_pwm, slope1_rpm)` (`0x0c + 0x28..0x34`) | `_nv027098rm` (`469f61..469fd1`) |
| `+0x44..+0x45` | `2` | `bFanStopSupported`, `bFanStopEnable` (`0x0c + 0x38..0x39`) | `_nv027098rm` (`469fd3..469fe2`) |
| `+0x48..+0x5b` | `20` | `fanStopLowerLimit`, `UpperLimit`, `LowerHysteresis`, `UpperHysteresis`, `IIRGainPower` (`0x0c + 0x3c..0x4c`) | `_nv027098rm` (`469fe5..46a00a`) |
| `+0x5c` | `4` | `fanStopPowerMinHoldTimens` = `(ms * 1_000_000) >> 10` (`0x0c + 0x50`) | `_nv027098rm` (`46a016..46a027: imul $0xf4240; shr $0xa`) |
| `+0x60` | `1` | `fanStopPwrTopologyIdx` (`PWR_CHANNEL` index or `0xff`; `0x0c + 0x54`) | `_nv027098rm` (`46a00d..46a013: mov %al,0x54(%rbx)`) |

### 4.2 Exact Dual-Slope Rounding & Hold-Time Conversion (`_nv027098rm`) `[D]`

```asm
; _nv027098rm (0x469f8e..0x469fcb): segment i -> i+1 (for i in 0..2)
  469f8e: sub    %edx,%r8d               ; d_tj  = tj[i+1]  - tj[i]   (SFXP24.8, > 0)
  469f91: sub    %r9d,%eax               ; d_pwm = pwm[i+1] - pwm[i]  (UFXP16.16, >= 0)
  469f9c: mov    %r8d,%edx
  469f9f: shl    $0x8,%eax               ; d_pwm << 8
  469fa2: sar    $1,%edx                 ; d_tj >> 1 (half-up rounding bias)
  469fa4: add    %edx,%eax
  469fa6: cltd
  469fa7: idiv   %r8d                    ; ((d_pwm << 8) + (d_tj >> 1)) / d_tj
  469faa: shl    $0x8,%eax               ; << 8 -> SFXP8.24 pwmSlope
  ...
  469fc0: sar    $1,%edx                 ; d_tj >> 1
  469fc2: shl    $0x10,%eax              ; d_rpm << 16
  469fc5: add    %edx,%eax
  469fc7: cltd
  469fc8: idiv   %r8d                    ; ((d_rpm << 16) + (d_tj >> 1)) / d_tj -> SFXP24.8 rpmSlope

; _nv027098rm (0x46a016..0x46a027): hold time in 1024 ns ticks (same as _nv027018rm:465f49)
  46a016: movzwl 0x60(%r12),%eax         ; fanStopPowerMinHoldTimems
  46a01c: imul   $0xf4240,%rax,%rax      ; * 1_000_000 ns/ms
  46a023: shr    $0xa,%rax               ; >> 10
  46a027: mov    %eax,0x50(%rbx)         ; entry + 0x5c
```

### 4.3 `FAN_POLICY` Sanity Checks (`_nv027115rm`, `_nv013306rm`, `_nv027113rm`) `[D]`

- **`_nv027115rm` (`0x004689d0`, `fanPolicySanityCheck_SUPER`):** Rejects `coolerIdx == 0xff` (`4689f7: cmp $0xff,%sil`) or unresolved cooler, and rejects **`samplingPeriodms == 0`** (`468a1f: cmpw $0x0,0x82(%rbx)` -> `0x40` `NV_ERR_INVALID_STATE`). Enforced consistently across both RM (`FanCoolerState::apply_vbios_config` / `PolicyState::load_vbios_in_place`) and PMU (`VbiosFanConfig::reject_zero_sampling_period_policies` / `emit_pmu_fan_policy_group`).
- **`_nv013306rm` (`0x0046a6b0`):** Calls `_nv027115rm`, verifies the referenced cooler supports PWM (`bUsePwm == 1`) or RPM (`bUsePwm == 0`, requiring `ACTIVE_PWM_TACH_CORR` with valid tachometer), then calls `_nv027113rm`.
- **`_nv027113rm` (`0x00469b50`):** Rejects `iirGainMin > iirGainMax`, zero `iirGainMax` / `iirGainShortTerm` / `iirFilterPower` / `iirLongTermSamplingRatio` / `iirFilterLowerHysteresis` / `iirFilterUpperHysteresis`, non-strict curve temperatures (`tj[0] >= tj[1]` or `tj[1] >= tj[2]`), decreasing `curve_pwm` / `curve_rpm`, `bFanStopEnable && !bFanStopSupported`, and when `bFanStopSupported`: `fanStopLowerLimit > fanStopUpperLimit`, `fanStopPowerMinHoldTimems == 0`, or (when `fanStopPwrTopologyIdx != 0xff`) `fanStopLowerHysteresis > fanStopUpperHysteresis` or `fanStopIIRGainPower == 0`.
- **FanStop `PWR_CHANNEL` topology index validation:** `fanStopPwrTopologyIdx` indexes the `PWR_CHANNEL` (`PWR_MONITOR`) topology group (`GROUPS[7]`, class `0x28`, BIT `'P'` slot `0x3c` Power Topology Table 2.0, exposed by `gv100_pmu_tables::pwr_channel_mask`), never `GROUPS[6]` (`PWR_DEVICE`, class `0x27`, BIT `'P'` slot `0x28`).

---

## 5. Prerequisites, `SCI_FAN` / `GPIO` Interaction & Ordering `[D]`/`[O]`

1. **Why PMU `RM_PMU_UNIT_FAN` is required on active-fan GV100 boards:** On Quadro GV100 (`10de:1dba`) and TITAN V (`10de:1d81`), `NV_PGC6_SCI_FAN_CFG0/1` (`0x118f10`/`0x118f14`, resolved from DCB GPIO pin `16` per `_nv051586rm` in [`reports/gv100-fan-cooler-rea/README.md`](../gv100-fan-cooler-rea/README.md)) is Level-2 PMU-privileged. Host RM retains read telemetry (`NV_PGC6_SCI_FAN_CFG0/1`, `NV_THERM_FAN_TACH` `0x20350`) and non-Level-2/fallback `SCI_FAN` write support (`#1271`), while closed-loop temperature-driven blower modulation runs inside the PMU once `FAN_COOLER`, `FAN_POLICY`, and `FAN_LOAD(1)` are uploaded.
2. **Offline preflight before PERF/PMGR uploads:** On boards where neither PMU power polling nor automatic VOLT requires `GROUPS[0..9]`, `pmu_fan_preflight_ready` validates the DCB GPIO table (`build_pmgr_gpio_into_scratch`), `gv100_pmu_tables::pwr_channel_mask`, and both `FAN_COOLER` / `FAN_POLICY` dry-runs offline before issuing any PMU RPCs, ensuring malformed fan/GPIO tables send zero RPCs and never risk latching the shared FBQ transport failed.
3. **Mandatory prerequisite chain (`PMGR_LOAD` -> `PMGR_GPIO_INIT_CFG` -> `THERM_DEVICE`/`THERM_CHANNEL` -> `FAN_COOLER` -> `FAN_POLICY` -> `FAN_LOAD(1)`):** `PMGR_GPIO_INIT_CFG` (`gpio_ready`) is required before `FAN_LOAD(1)` so PMU owns the board's DCB fan PWM/tach GPIO pins, and the uploaded live `THERM_CHANNEL` mask (`0xffff`, slots `0..15` bound to GPU TSENSE `THERM_DEVICE[0]`) is propagated directly into `emit_pmu_fan_policy_group`.
4. **Priority relative to optional VOLT & power copy-outs:** On INA3221 active-fan boards (`!want_pmu_power`, `PmgrPostUploadOrder::FanThenVolt`), `PMGR`/`GPIO`/`THERM` prerequisites and `FAN_LOAD(1)` run **before** optional VBIOS VOLT scaling so an optional VOLT timeout cannot prevent blower curve activation. On boards requiring PMU board-power polling (`want_pmu_power`, `PmgrPostUploadOrder::PowerThenFan`), `pmu_run_power_copy_outs` runs **before** optional fan setup so fan rejections cannot prevent initial `status_shape` arming or power acquisition.

---

## 6. Accepted Fail-Closed Boundaries

PR `#1315`'s accepted fail-closed limits are documented alongside PR `#1271` and PR `#1313` in [`docs/v100-notes.md`](../../docs/v100-notes.md#accepted-fail-closed-boundaries-gv100-pmu-active-fan-curve):

- **Active-fan cooling safety gate on PMU-owned `SCI_FAN` boards:** On active-fan boards dependent on Level-2 PMU-owned `SCI_FAN` closed-loop cooling (`10de:1dba` Quadro GV100, `10de:1d81` TITAN V, or any VBIOS active cooler bound to `SCI_FAN`), if `FAN_LOAD(1)` is not confirmed `Loaded` (`NotLoaded` or `LoadUncertain`, including VBIOS/GPIO parse rejection or prior shared-FBQ transport failure), GPU open stays alive on VBIOS boot blower PWM + BAR0 silicon thermal throttling, logs Stage 11 step 6 (`0x8000_005a`), and refuses both LOGIC voltage raises and P0 clock boosts above safe boot defaults (`p0_fan_cooling_blocked = true`) while keeping passive Tesla V100 (`ConfirmedPassive`) exempt and preserving mandatory pending voltage/Phase 3 teardown rollback.
- **PMU board-power copy-out ordering & degraded shared-FBQ telemetry:** When `want_pmu_power` is active, `pmu_run_power_copy_outs` arms `status_shape` and acquires initial board power before optional fan RPCs; if a subsequent fan RPC faults the shared FBQ transport, later `pmu_power_read` polls fail closed cleanly (`status_shape = None`, Stage 8 logged) without speculative PMU resets.
- **Ambiguous `FAN_LOAD(1)` ownership (`PmuFanState::LoadUncertain`) & unconfirmed `FAN_LOAD(0)` teardown:** A missed `FAN_LOAD(1)` reply after doorbell publication (`Ok(TIMEOUT)` with latched transport failure) or transport `Err` is classified as `PmuFanLoadReply::Uncertain` -> `PmuFanState::LoadUncertain`; teardown never masks unconfirmed `FAN_LOAD(0)` release (recording `NOTE_PMU_FAN_UNLOAD_INCOMPLETE` `0x504d_007d` and failing the PMU runtime hold outcome cleanly without hiding an existing retirement error).
- **Immutability of unpushed PMU cooler limits in `0x2080_c531`:** Runtime does not push live `FAN_COOLER BOARDOBJGRP_SET` updates to the running PMU; `FanCoolerState::apply_cooler_control` (PR `#1271`) returns `NV_ERR_NOT_SUPPORTED` for unapplied cooler limit/gain or RPM simulation mutations while preserving standard NVML read-modify-write manual duty and `bDefault=1` AUTO restore.

---

## 7. Reproducing Verification

```sh
# With the canonical stock 580.178.04 binary present (fails if missing or mismatched):
python3 reports/gv100-pmu-fan-curve-rea/verify_pmu_fan_curve_rea.py --require-binary

# Offline CI mode (exits 0 with a skip notice when the proprietary binary is absent):
python3 reports/gv100-pmu-fan-curve-rea/verify_pmu_fan_curve_rea.py --binary /nonexistent
```
