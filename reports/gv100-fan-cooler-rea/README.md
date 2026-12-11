# GV100 Active-Fan Cooler & Policy Telemetry — Stock `580.178.04` REA Derivation

Static disassembly (`[D]`) derivation for PR `#1271` (`gv100/active-fan-cooler-telemetry`), establishing exact register, VBIOS table, GPIO routing, and RM control parity against NVIDIA proprietary driver **`580.178.04`** (`nv-kernel.o_binary`) on Volta `GV100` active-fan SKUs (Quadro GV100 `10de:1dba`, TITAN V `10de:1d81`) while keeping passive datacenter SKUs (Tesla V100 `10de:1db1/1db4/1db5/1db6/1db8/1df6`) inactive.

## Provenance & Evidence Categories

| Field | Value |
|---|---|
| Reference driver | NVIDIA Linux proprietary `580.178.04` |
| Inspected binary | `nv-kernel.o_binary` (ELF64 x86-64 relocatable object) |
| File size | `112,677,456` bytes |
| SHA-256 | `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b` |
| `.text` section | ELF VA `0x0`, file offset `0x40`, size `0xe7e864` |
| Verifier script | [`verify_fan_cooler_rea.py`](verify_fan_cooler_rea.py) (`python3 reports/gv100-fan-cooler-rea/verify_fan_cooler_rea.py --require-binary`) |

**Strict evidence separation (`AGENTS.md §1`):**
- **`[D]` (Static disassembly / `.rodata` inspection):** Every symbol, register offset, bitmask, `.rodata` format string, and RM control table entry in Sections 1–4 below was extracted directly from `nv-kernel.o_binary` (`5269a23f...`) using `readelf` and `objdump`.
- **`[T]` / `[O]` (Live hardware execution):** **Not claimed in this report.** Active-fan Quadro GV100 (`10de:1dba`) and TITAN V (`10de:1d81`) live hardware telemetry/write tests are tracked separately from this static derivation; passive Tesla V100 hardware remains gated off with zero fan channels exposed.

---

## 1. Hardware PWM & GPIO Source Routing `[D]`

### 1.1 Summary Table `[D]`

| Symbol | `.text` VA | Size | Hardware registers / immediates | Derived contract |
|---|---:|---:|---|---|
| `_nv051586rm` | `0x0096daa0` | `0x153` | `outHwEnum` `0x59`/`0x5c`/`0x5e`/`0x5d`/`0x57`; `0x118f10` bit 27 (`0x8000000`), pin `0x10` (`16`), `off_en == 1 && on_en == 1` | Maps GPIO pin to `RM_PMU_PMGR_PWM_SOURCE`: `0x59 -> 1` (`PMGR_FAN`), `0x5c -> 2` (`PMGR_PWM`), `0x5e -> 3` (`THERM_PWM`), `0x5d -> 4` (`THERM_VID_PWM_0`, voltage rail — excluded from fan), `0x57 -> 5` (`THERM_VID_PWM_1`, voltage rail — excluded from fan), `0x00` + pin 16 + `off_en==1` + `on_en==1` + `SCI_FAN_CFG0[27]==1 -> 10` (`0xa`, `SCI_FAN`). |
| `_nv051329rm` | `0x00933360` | `0xec` | `0x118f10` (`NV_PGC6_SCI_FAN_CFG0`), `0x118f14` (`NV_PGC6_SCI_FAN_CFG1`), mask `0x1fff`, `not %eax; shr $0x1f` | Reads `SCI_FAN` (`source == 0xa`, else `0x2c` `NV_ERR_INVALID_ARGUMENT`): 13-bit period `[12:0]` from `0x118f10`, 13-bit duty `[12:0]` from `0x118f14`, `*pbDone = !(raw1 >> 31)` (bit 31 `0` = done, `1` = pending). |
| `_nv051334rm` | `0x00933450` | `0x112` | `0x118f10`, `0x118f14`, `0x1fff`, `0xffffe000`, `0x7fffffff`, `0x80000000` | Writes `SCI_FAN` (`source == 0xa`): masks `[12:0]` preserving `[31:13]`; if `CFG1` bit 31 (`UPDATE_TRIGGER`) is already set (`test %edx,%edx; js`), clears bit 31 (`and $0x7fffffff`) on `0x118f14` first, then writes `0x118f10` (`CFG0`) followed by `0x118f14 \| 0x80000000` (`CFG1 \| UPDATE_TRIGGER`). |
| `_nv051339rm` | `0x00933570` | `0x6a` | `0x118f10`, `shr $0x18; and $0x1` | Queries `SCI_FAN` (`source == 0xa`) active/enable bit `[24]` from `0x118f10` (else `0x56` `NV_ERR_NOT_SUPPORTED`). |
| `_nv051635rm` | `0x0096cc30` | `0x12c` | `0xe11c`/`0xe120` (`NV_PMGR_FAN0/1`), `0xe114`/`0xe118` (`NV_PMGR_PWM0/1`), mask `0xffffff`, `not %eax; shr $0x1f` | Reads `PMGR_FAN` (`source == 1`) and `PMGR_PWM` (`source == 2`): 24-bit `[23:0]` period/duty and bit 31 `SETTING_NEW_PENDING` (`0` = done). |
| `_nv051639rm` | `0x0096d270` | `0x18b` | `0xe11c`/`0xe120`, `0xe114`/`0xe118`, `0xffffff`, `0xff000000`, `0x40000000` | Writes `PMGR_FAN` / `PMGR_PWM`: preserves `[31:24]`, short-circuits if both unchanged, writes `PWM0` before `PWM1 \| 0x40000000` (bit 30 `SETTING_NEW_TRIGGER`). |
| `_nv059254rm` | `0x00a8bf50` | `0x20e` | `0x200d8`/`0x200dc` (`NV_THERM_PWM0/1`, `0x1fff`); `0x20340..0x2034c` (`THERM_VID_PWM`, `0xfff`) | Reads `THERM_PWM` (`source == 3`): 13-bit `[12:0]` period/duty and bit 31 `SETTING_NEW_PENDING`. Confirms sources `4`/`5` (`0x5d`/`0x57`) map to `0x20340 + 8*i` (12-bit VID voltage regulator PWM, intentionally excluded in `fan_cooler.rs`). |
| `_nv059261rm` | `0x00a8c160` | `0x2a2` | `0x200d8`/`0x200dc`, `0x1fff`, `0xffffe000`, `0x40000000` | Writes `THERM_PWM` (`source == 3`): preserves `[31:13]`, short-circuits if both unchanged, writes `0x200d8` (`PWM0`) before `0x200dc \| 0x40000000` (bit 30 `SETTING_NEW_TRIGGER`). |

> **Note on `NV_PGC6_SCI_FAN_ACT0` (`0x118f18`) and `NV_PGC6_SCI_FAN_ACT1` (`0x118f1c`) `[D]`:**
> Scanning the entire `.text` section of `580.178.04` `nv-kernel.o_binary` finds **0 direct immediate references** to `0x118f18` or `0x118f1c`. Host RM reads and writes only the shadow configuration registers `NV_PGC6_SCI_FAN_CFG0` (`0x118f10`) and `NV_PGC6_SCI_FAN_CFG1` (`0x118f14`); the SCI hardware latches `CFG0`/`CFG1` into `ACT0`/`ACT1` when bit 31 (`UPDATE_TRIGGER`) is asserted. This is why `fan_cooler.rs`'s same-duty write-permission probe writes `CFG1` with bit 31 clear (shadow-only) so the live fan output (`ACT1`) does not glitch.

### 1.2 Verbatim `objdump -d` Excerpts `[D]`

#### `_nv051586rm` (`0x0096daa0`): GPIO `outHwEnum` -> PWM source + `SCI_FAN` pin-16 rule
```asm
  96dad8: 0f b6 45 0d             movzbl 0xd(%rbp),%eax
  96dadc: 3c 5c                   cmp    $0x5c,%al              ; 0x5c -> 2 (PMGR_PWM)
  96dade: 0f 84 7c 00 00 00       je     96db60 <_nv051586rm+0xc0>
  96dae6: 3c 5d                   cmp    $0x5d,%al              ; 0x5d -> 4 (THERM_VID_PWM_0)
  96dae8: 74 46                   je     96db30 <_nv051586rm+0x90>
  96daea: 3c 5e                   cmp    $0x5e,%al              ; 0x5e -> 3 (THERM_PWM)
  96daec: b8 03 00 00 00          mov    $0x3,%eax
  96daf1: 44 0f 44 e0             cmove  %eax,%r12d
  ...
  96db10: 3c 57                   cmp    $0x57,%al              ; 0x57 -> 5 (THERM_VID_PWM_1)
  96db12: 74 0c                   je     96db20 <_nv051586rm+0x80>
  96db14: 3c 59                   cmp    $0x59,%al              ; 0x59 -> 1 (PMGR_FAN)
  96db16: 75 50                   jne    96db68 <_nv051586rm+0xc8>
  96db18: 41 bc 01 00 00 00       mov    $0x1,%r12d
  ...
  96db68: 84 c0                   test   %al,%al                ; outHwEnum == 0 -> check SCI_FAN
  96db6a: 75 89                   jne    96daf5 <_nv051586rm+0x55>
  ...
  96db8f: b9 10 8f 11 00          mov    $0x118f10,%ecx         ; read NV_PGC6_SCI_FAN_CFG0
  ...
  96dba0: 41 83 fe 10             cmp    $0x10,%r14d            ; pin == 16
  96dba4: 0f 85 4b ff ff ff       jne    96daf5 <_nv051586rm+0x55>
  96dbaa: 80 7d 0e 01             cmpb   $0x1,0xe(%rbp)         ; off_enable == 1
  96dbae: 0f 85 41 ff ff ff       jne    96daf5 <_nv051586rm+0x55>
  96dbb4: 80 7d 0f 01             cmpb   $0x1,0xf(%rbp)         ; on_enable == 1
  96dbb8: 0f 85 37 ff ff ff       jne    96daf5 <_nv051586rm+0x55>
  96dbbe: a9 00 00 00 08          test   $0x8000000,%eax        ; SCI_FAN_CFG0[27] ENABLE
  96dbc3: b8 0a 00 00 00          mov    $0xa,%eax              ; 10 = SCI_FAN
  96dbc8: 44 0f 45 e0             cmovne %eax,%r12d
```

#### `_nv051334rm` (`0x00933450`): `SCI_FAN` write sequence (`CFG0`/`CFG1` + bit-31 trigger clear/set)
```asm
  93346a: 83 fa 0a                cmp    $0xa,%edx              ; source == SCI_FAN (10)
  93346d: 74 11                   je     933480 <_nv051334rm+0x30>
  ...
  93348e: b9 10 8f 11 00          mov    $0x118f10,%ecx         ; read CFG0
  933496: 81 e3 ff 1f 00 00       and    $0x1fff,%ebx           ; 13-bit duty
  ...
  9334a1: b9 14 8f 11 00          mov    $0x118f14,%ecx         ; read CFG1
  ...
  9334c0: 81 e1 ff 1f 00 00       and    $0x1fff,%ecx
  9334c6: 25 00 e0 ff ff          and    $0xffffe000,%eax       ; preserve CFG0[31:13]
  9334d2: 25 00 e0 ff ff          and    $0xffffe000,%eax       ; preserve CFG1[31:13]
  ...
  9334e6: 85 d2                   test   %edx,%edx              ; bit 31 already set?
  9334e8: 78 46                   js     933530 <_nv051334rm+0xe0>
  9334ea: ...
  9334f3: b9 10 8f 11 00          mov    $0x118f10,%ecx         ; write CFG0
  9334fc: 81 cb 00 00 00 80       or     $0x80000000,%ebx       ; set bit 31 UPDATE_TRIGGER
  ...
  933510: b9 14 8f 11 00          mov    $0x118f14,%ecx         ; write CFG1 | BIT(31)
  ...
  ; clear-pending helper when CFG1[31] was already set:
  93353a: b9 14 8f 11 00          mov    $0x118f14,%ecx
  933547: b9 14 8f 11 00          mov    $0x118f14,%ecx
  93354e: 25 ff ff ff 7f          and    $0x7fffffff,%eax       ; clear bit 31 before reprogramming
```

#### `_nv059261rm` (`0x00a8c298`): `NV_THERM_PWM0/1` write sequence (bit-30 trigger)
```asm
  a8c2a7: b9 d8 00 02 00          mov    $0x200d8,%ecx          ; read NV_THERM_PWM0
  a8c2b1: 41 81 e4 ff 1f 00 00    and    $0x1fff,%r12d          ; 13-bit duty
  ...
  a8c2c2: b9 dc 00 02 00          mov    $0x200dc,%ecx          ; read NV_THERM_PWM1
  ...
  a8c307: b9 d8 00 02 00          mov    $0x200d8,%ecx          ; write NV_THERM_PWM0
  ...
  a8c31e: b9 dc 00 02 00          mov    $0x200dc,%ecx          ; write NV_THERM_PWM1
  a8c323: 41 81 c8 00 00 00 40    or     $0x40000000,%r8d       ; bit 30 SETTING_NEW_TRIGGER
```

---

## 2. Tachometer (`NV_THERM_FAN_TACH`) & Max-Fan Status `[D]`

| Symbol | `.text` VA | Size | Register / constants | Derived contract |
|---|---:|---:|---|---|
| `_nv059078rm` | `0x00a89b00` | `0xa0` | `0x20350` (`NV_THERM_FAN_TACH`), `0xf4240` (`1,000,000` Hz), `shr $0x19; and $0x3`, `0x7ffff` | Pascal/Volta tachometer decoder: `numerator = 1_000_000 << ((raw >> 25) & 3)`; `period = raw & 0x7ffff`; returns `period = 0` (0 RPM) if `period == 0` or `period == 0x7ffff` (overflow/stalled). |
| `_nv059084rm` | `0x00a8a610` | `0x1c` | `0x204b0` (`NV_THERM_MAXFAN_STATUS`) | Direct BAR0 read of thermal max-fan event mask at `0x204b0`. |

```asm
; _nv059078rm (0xa89b1b..0xa89b67)
  a89b1b: b9 50 03 02 00          mov    $0x20350,%ecx          ; NV_THERM_FAN_TACH
  ...
  a89b33: ba 40 42 0f 00          mov    $0xf4240,%edx          ; 1 MHz base clock
  a89b38: 89 c1                   mov    %eax,%ecx
  a89b3a: c1 e9 19                shr    $0x19,%ecx             ; [26:25] window log2 (0..3)
  a89b3d: 83 e1 03                and    $0x3,%ecx
  a89b40: d3 e2                   shl    %cl,%edx               ; numerator = 1_000_000 << window_len
  a89b42: 89 13                   mov    %edx,(%rbx)
  a89b44: 25 ff ff 07 00          and    $0x7ffff,%eax          ; [18:0] 19-bit period
  a89b49: 74 15                   je     a89b60 <_nv059078rm+0x60>
  a89b4b: 3d ff ff 07 00          cmp    $0x7ffff,%eax          ; overflow -> 0
  a89b50: 74 0e                   je     a89b60 <_nv059078rm+0x60>
  a89b52: 41 89 04 24             mov    %eax,(%r12)
```

---

## 3. VBIOS BIT `'P'` Fan Tables, DCB GPIO & Mandatory Activation Gate `[D]`

### 3.1 BIT `'P'` Pointers & Activation Gate `[D]`

| Symbol | `.text` VA | Size | Offsets / `.rodata` unpack strings | Derived contract |
|---|---:|---:|---|---|
| `_nv037435rm` | `0x002610e0` | `0x1c75` | `cmp $0x5f` -> `.rodata+0x4c4a6ae` (`"24d"`), `cmp $0x57` -> `"22d"`; `0x124(%rbp)` -> `0x430(%r12)` | Unpacks BIT `'P'` v2 payload into `0xcc(%rbp)` (`u32` array): `0x124 - 0xcc = 0x58` (`FanCoolerTablePtr`) and `0x128 - 0xcc = 0x5c` (`FanPolicyTablePtr`) copied together as a 64-bit word to `OBJVBIOS+0x430` / `+0x434`. |
| `_nv059991rm` | `0x0025c080` | `0x55` | `mov 0x430(%rdi),%eax` | Returns `FanCoolerTablePtr` (BIT `'P'` `+0x58`). |
| `_nv059992rm` | `0x0025c0e0` | `0x55` | `mov 0x434(%rdi),%eax` | Returns `FanPolicyTablePtr` (BIT `'P'` `+0x5c`). |
| `_nv000199rm` | `0x002b5010` | `0xbb` | `_nv059991rm`, `and $0xfffffff0; cmp $0x10`, calls `_nv013029rm` | Returns `0x56` (`NV_ERR_NOT_SUPPORTED`) when pointer is `0`; requires Fan Cooler Table version `0x1x`. |
| `_nv000200rm` | `0x002b50d0` | `0x110` | `_nv059992rm`, calls `_nv013030rm` | Returns `0x56` (`NV_ERR_NOT_SUPPORTED`) when pointer is `0`; dispatches Fan Policy Table 1.0 parser. |
| `_nv027163rm` | `0x0046ddb0` | `0xf7` | `_nv027043rm` (coolers) -> `_nv027079rm` (policies) -> `movb $0x1, 0x139(%rbx)` | Sets `OBJFAN.bInitialized` (`+0x139`) **only** when both Fan Cooler Table and Fan Policy Table succeed. If either table is absent (as on passive Tesla V100 VBIOS) or malformed, `0x139` stays `0` and all 8 RM fan controls return `0x56` (`NV_ERR_NOT_SUPPORTED`). |

### 3.2 Fan Cooler Table 1.0 (`_nv013029rm` @ `0x002b40f0`, size `0x4e7`) `[D]`

- **Header unpack formats (`.rodata`):** `"2b"` (version/headerSize probe), `"4b"` (`hdrSize <= 5`), `"6b"` (`6..=7`), `"8b"` (`8`), `"9b"` (`>= 9`, carrying `coolerIdx[4]` at `+0x04..+0x07` and header `flags` at `+0x08`).
- **Entry unpack formats (`.rodata`):**
  - `entrySize` in `22..=25` (`cmp $0x15` / `cmp $0x19`): `"2b5d"` (`22` bytes — absent `param5` leaves `maxFanPwm = 0`).
  - `entrySize >= 26`: `"2b6d"` (`26` bytes — includes `param5` with `pwmFloorLimitOffset` in `[7:0]` and `maxFanPwm` in `[15:8]`).
- **Cooler types:** Type `1` (`ACTIVE_PWM`) ignores `propGain`/`pwmFloorLimitOffset`; type `2` (`ACTIVE_PWM_TACH_CORR`) unpacks `param4[15:0]` (`propGain` at `0x2b4261`) and `param5[7:0]` (`pwmFloorLimitOffset` rounded `pct -> UFXP16.16` via `imul $0x51eb851f; shr $0x25; cmp $0x32; seta`).

### 3.3 Fan Policy Table 1.0 (`_nv013030rm` @ `0x002b45e0`, size `0x51f`) `[D]`

- **Header unpack formats (`.rodata`):** `"2b"`, `"4b"`, `"5b"`, `"6b"`.
- **Entry unpack formats (`.rodata`):** `"3b1w7d"` (`entrySize` `33..=52`, minimum `33` B), `"3b1w12d"` (`entrySize == 53`), `"3b1w12d1b"` (`entrySize >= 54`).
- **Field encodings verified at `0x2b4830..0x2b4935`:**
  - `SFXP11.5` temperatures shifted left by 3 (`lea 0x0(,%rsi,8),%eax; and $0x7fff8,%eax`) into `SFXP24.8`.
  - `flags` byte: bit 0 = `!bUsePwm`, bit 1 = `bFanStopSupported` (`shr $1; and $1`), bit 2 = `bFanStopEnable` (`shr $2; and $1`).
  - `pwm` percentages converted to `UFXP16.16` using the same rounded `/100` reciprocal (`0x51eb851f`, `cmp $0x32; seta`).

### 3.4 DCB GPIO Table & Polarity (`_nv059910rm`, `_nv030016rm`, `_nv027034rm`) `[D]`

| Symbol | `.text` VA | Key instruction | Derived contract |
|---|---:|---|---|
| `_nv059910rm` | `0x002b6ab0` | `2b6e40: test $0x40,%al; jne 2b6d78` | DCB GPIO entry `skipEntry` (`w0 & 0x40`) must be ignored during pin/function lookup. |
| `_nv030016rm` | `0x009e3480` | `9e34d8: cmpb $0x0,0x75f(%rdi,%rax,1); sete %r10b` | `gpioIsActiveLow`: returns `true` iff `on_data == 0` (independent of `off_data`). |
| `_nv027034rm` | `0x00464b70` | `464bb9: cmp $0xff,%eax; je 464be0 (movb $0x0, 0x90(%rbx))` | Clears `bTachSupported` when DCB tachometer GPIO function fails to resolve to a physical pin (`0xff`). |

---

## 4. RM Fan 2.0/3.0 Control Table (`0x2080_852e..0x2080_c535`) `[D]`

> **Note on RM command IDs `[D]`:** In `580.178.04`, Fan 2.0/3.0 controls live in subdevice (`0x2080`) category `0x05` (`NV2080_CTRL_THERMAL`, command IDs `0x2080_852e..0x2080_c535`; category `0x24` `0x2080_24xx` in `.rodata` is a separate GPU/BIOS control group).

Each entry in the `.rodata` RM control export table is 32 bytes: `+0x00 pHandler` (`.rela.rodata` reloc), `+0x08 flags`, `+0x10 cmd`, `+0x14 paramsSize`, `+0x18 pExport` (`_nv003269rm`):

| `.rodata` offset | Command ID | RM Control Name | 580 Size | Flags | Handler Symbol | Handler VA | `OBJFAN+0x139` gate |
|---:|---|---|---:|---:|---|---:|---|
| `0x04db17c0` | `0x2080_852e` | `NV2080_CTRL_CMD_FAN_COOLER_GET_INFO` | `528` (`0x210`) | `0x48` | `_nv057638rm` | `0x00463730` | `0x463760` (`0x56` if `0`) |
| `0x04db17e0` | `0x2080_852f` | `NV2080_CTRL_CMD_FAN_COOLER_GET_STATUS` | `776` (`0x308`) | `0x48` | `_nv057639rm` | `0x00463880` | `0x4638a9` (`0x56` if `0`) |
| `0x04db1800` | `0x2080_8530` | `NV2080_CTRL_CMD_FAN_COOLER_GET_CONTROL` | `912` (`0x390`) | `0x48` | `_nv057637rm` | `0x00463940` | `0x463982` (`0x56` if `0`) |
| `0x04db3ca0` | `0x2080_c531` | `NV2080_CTRL_CMD_FAN_COOLER_SET_CONTROL` | `912` (`0x390`) | `0x44` *(admin)* | `_nv057640rm` | `0x00463ba0` | `0x463bd2` (`0x56` if `0`) |
| `0x04db1820` | `0x2080_8532` | `NV2080_CTRL_CMD_FAN_POLICY_GET_INFO` | `336` (`0x150`) | `0x48` | `_nv057644rm` | `0x00468180` | `0x4681b0` (`0x56` if `0`) |
| `0x04db1840` | `0x2080_8533` | `NV2080_CTRL_CMD_FAN_POLICY_GET_STATUS` | `584` (`0x248`) | `0x48` | `_nv057645rm` | `0x00468320` | `0x468349` (`0x56` if `0`) |
| `0x04db1860` | `0x2080_8534` | `NV2080_CTRL_CMD_FAN_POLICY_GET_CONTROL` | `1488` (`0x5d0`) | `0x48` | `_nv057643rm` | `0x004683e0` | `0x468412` (`0x56` if `0`) |
| `0x04db3cc0` | `0x2080_c535` | `NV2080_CTRL_CMD_FAN_POLICY_SET_CONTROL` | `1488` (`0x5d0`) | `0x44` *(admin)* | `_nv057646rm` | `0x00468640` | `0x468672` (`0x56` if `0`) |

### Per-Entry Encoders & Rounding `[D]`

| Symbol | `.text` VA | Role | Verified layout / math |
|---|---:|---|---|
| `_nv013269rm` | `0x00466140` | Cooler `GET_STATUS` (`ACTIVE_PWM`) | `0x466238..0x46629d`: computes rounded `UFXP16.16` RPM ratio `(num << 16) / denom` with half-up tie-breaking (`shr $1,%ecx; cmp %ecx,%edx; seta %dl; add %edx,%eax`), stored to `+0x08` (`levelMin`), `+0x10` (`levelCurrent`), `+0x14` (`levelTarget`). |
| `_nv013270rm` / `_nv013271rm` | `0x00466720` / `0x00466820` | Cooler `GET_CONTROL` / `SET_CONTROL` (`ACTIVE_PWM`) | Serializes/deserializes `pwmMin` (`+0x28`), `pwmMax` (`+0x2c`), `bPwmSimActive` (`+0x30`), `pwmSimValue` (`+0x34`). |
| `_nv027107rm` / `_nv027108rm` / `_nv027100rm` | `0x004676a0` / `0x00468c50` / `0x0046a110` | Policy `GET_INFO` | Copies `coolerIdx` (`+0x04`), `samplingPeriodms` (`+0x06`), and IIR dual-slope flags/limits (`+0x01..+0x06` sub-struct). |
| `_nv027097rm` / `_nv027099rm` | `0x0046a300` / `0x0046a420` | Policy `GET_CONTROL` / `SET_CONTROL` | Copies IIR gains (`+0x04..+0x0c`), filter power/ratio (`+0x10..+0x11`), hysteresis (`+0x14..+0x18`), 3×12-byte curve points (`+0x1c..+0x3f`), `bFanStopEnable` (`+0x40`), stop limits (`+0x44..+0x48`), and `fanStopIIRGain` / `fanStopPower` (`+0x4c..+0x54`). |

---

## 5. Linux `hwmon` Scaling & SKU Gating (`nvdriver` Adapter Design)

The Linux `hwmon` sysfs interface (`kernel-open/nvidia/hwmon_adapter.c`, `src/nvidia/src/gpu/fan_cooler.rs`) is an `nvdriver` kernel-interface addition (stock `nvidia.ko` does not register a Linux `hwmon` device):

- **PWM scaling (`fxp16_16_to_pwm255`):** Converts `UFXP16.16` duty (`0..=0x1_0000`) from Section 1/4 into Linux `hwmon` `pwm1` (`0..=255`) with half-up rounding: `((clamped * 255) + 0x8000) >> 16`.
- **`pwm1_enable`:** Reports `1` when manual override (`0x2080_c531`) is active, `2` when automatic fan policy control is active.
- **`fan1_input`:** Reports decoded integer RPM from `NV_THERM_FAN_TACH` (`0x20350`, Section 2) when `tach_supported && rpm_valid`.
- **Per-channel freshness (`fan_pub_seq[3]`):** `fan1_input`, `pwm1`, and `pwm1_enable` maintain independent publication sequence numbers and `jiffies` timestamps separate from GPU temperature/power channels so GSP-RM or thermal polls never clobber fan telemetry freshness.
- **SKU visibility:** Exposed (`0444`) only on active-fan Volta `GV100` PCI IDs (`10de:1dba` Quadro GV100, `10de:1d81` TITAN V); hidden completely on passive datacenter Tesla V100 SKUs (`10de:1db1/1db4/1db5/1db6/1db8/1df6`). Unpopulated or waterblocked active-SKU cards report `-ENODATA` until a valid VBIOS + BAR0 sample is published.

---

## 6. Reproducing Verification

```sh
# With the stock 580.178.04 binary present (fails if missing or mismatched):
python3 reports/gv100-fan-cooler-rea/verify_fan_cooler_rea.py --require-binary

# Offline CI mode (gracefully skips with exit 0 when the proprietary binary is absent):
python3 reports/gv100-fan-cooler-rea/verify_fan_cooler_rea.py
```
