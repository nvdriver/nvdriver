# GV100 VBIOS-Driven PMU VOLT, PWR_POLICY v3x, THERM_CHANNEL, and Workstation P0 Boost REA

## Provenance

All static disassembly (`[D]`) findings in this report were derived directly from the closed-source NVIDIA Linux kernel driver object shipped in 580.178.04:

- **Binary:** `nv-kernel.o_binary` (ELF 64-bit LSB relocatable, x86-64)
- **File size:** `112,677,456` bytes
- **SHA-256:** `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`
- **Relevant ELF sections:**
  - `.text` (`shndx=1`): file offset `0x40`, size `0xe7e864`
  - `.data` (`shndx=3`): file offset `0xe7e8c0`, size `0x19edd0`
  - `.rodata` (`shndx=5`): file offset `0x101d6a0`, size `0x4eb4b20`

Reproduce all `[D]` assertions with:

```sh
python3 reports/gv100-pmu-volt-boost-rea/verify_pmu_volt_boost_rea.py --require-binary
```

(Without `--require-binary`, the verifier exits `0` with a skip notice when `nv-kernel.o_binary` is not present in the checkout.)

## Evidence Categories

Following `AGENTS.md §1.3`, evidence categories are kept strictly separate:

- **`[D]` Static disassembly / ELF table inspection** of stock 580.178.04 `nv-kernel.o_binary`.
- **`[O]` Previously recorded stock 580 BAR0/BAR2 mmiotrace and super-surface dumps** already checked into this repository (`reports/original-mmiotrace-b3-first/b3-bar0.txt` and `src/nvidia/src/gpu/gv100_pmu_tables.rs` group offsets).
- **`[T]` Clean-room Rust implementation, offline unit tests, EDU guest build, and `nvidia_rs.ko` module/codegen gate** on this branch (no new bare-metal hardware execution is claimed in this report).

---

## 1. `[D]` VBIOS `BIT 'P'` v2 Parsers (`VOLT_RAIL`, `VOLT_DEVICE_PWM`, `VOLT_POLICY`, `PWR_POLICY v3x`, `THERM_CHANNEL`)

`BIT 'P'` v2 table directory offsets are decoded in `_nv013060rm` (`.text+0x266cb0`, size `0x3533`, matching slot indices `0x48`, `0x68`, `0x6c`, `0x70`).

### 1.1 `VOLT_RAIL` v1.x Progressive Field Ladder & v2.x (`_nv000915rm`, `.text+0x2a5290`, size `0x51a`)

`_nv000915rm` parses VBIOS `BIT 'P'` `+0x68` (`VOLT_RAIL` table), enforcing the exact v1.x progressive entry-size ladder (`es = 7..=13`, supporting both Tesla V100-PCIE `es=12` and Quadro GV100 `es=13`):

```text
2a53f0: mov    0x40(%rbp),%edx          ; entry_size
2a53f3: cmp    $0xd,%edx                ; es == 13 (Quadro GV100 v1x)
2a53f6: ja     2a5458 <_nv000915rm+0x1c8>
2a53f8: je     2a56e0 <_nv000915rm+0x450>
2a53fe: cmp    $0xc,%edx                ; es == 12 (Tesla V100-PCIE v1x)
2a5407: cmp    $0xb,%edx
2a5410: cmp    $0xa,%edx
2a5419: cmp    $0x9,%edx
2a5422: cmp    $0x8,%edx
2a5433: cmp    $0x7,%edx                ; minimum v1x entry size = 7
```

### 1.2 `VOLT_DEVICE_PWM` Signed 22-Bit Base/Scale & Operation Type (`_nv000275rm`, `.text+0x2a9290`, size `0x103e`)

`_nv000275rm` parses VBIOS `BIT 'P'` `+0x6c` (`VOLT_DEVICE` table):

- Rejects out-of-range `raw_op` (`param1 > 0x03ff_ffff` -> `raw_op > 3`) at `2a948c: cmp $0x3ffffff,%eax`.
- Guards optional `param5` (`es >= 32`) at `2a93b8: cmp $0x1f,%r8d` and `2a999e: cmpl $0x1f,0x7c(%rbp)`.
- Sign-extends 22-bit signed `volt_base` and `volt_offset_scale` (supporting both positive- and negative-slope VRMs) via exact shift-and-mask:

```text
2a95a7: shl    $0xa,%eax                ; move sign bit 21 into bit 31
2a95aa: sar    $0x1f,%eax               ; broadcast sign bit to 0x0000_0000 or 0xffff_ffff
2a95ad: and    $0xffffff,%edx           ; low 24 bits of VBIOS field
2a95b3: shl    $0x16,%eax               ; sign bits [31:22]
2a95b6: or     %edx,%eax                ; signed i32 microvolts
```

### 1.3 `VOLT_POLICY` v1.x / v2.x & Type Map (`_nv000276rm`, `.text+0x2aa2d0`, size `0x993`)

`_nv000276rm` parses VBIOS `BIT 'P'` `+0x70` (`VOLT_POLICY` table), accepting versions `0x10` (`2aa330: cmp $0x10,%al`) and `0x20` (`2aa338: cmp $0x20,%al`), and maps VBIOS policy types through `.rodata+0x4c4c250` (`[0x07, 0x05, 0x08, 0x01]`).

### 1.4 `VOLT_RAIL` Device Registration (`_nv016645rm`, `.text+0x9ca5f0`, size `0x12f`) & PMU Entry Serialization (`_nv060754rm`, `.text+0x9ceaf0`, size `0x21e`)

`_nv016645rm` registers each emitted `VOLT_DEVICE` index onto its parent `VOLT_RAIL`:

```text
9ca60a: cmp    $0x1,%r8b                ; op == 1 (DEFAULT)
9ca60e: je     9ca640                   ;   store dev_idx -> +0x2c, then set bit in +0x54 mask
9ca613: cmp    $0x3,%r8b                ; op == 3 (SLEEP): skip +0x54 mask
9ca619: cmp    $0x4,%r8b                ; op == 4 (IPC_VMIN)
9ca61d: je     9ca670                   ;   store dev_idx -> +0x2d, skip +0x54 mask
9ca623: lea    0x54(%rbx),%rdi          ; voltDevMask |= (1 << dev_idx) via _nv018042rm
```

`_nv060754rm` serializes `VOLT_RAIL_3X` into the PMU super-surface entry (`+0x06..+0x0e` VFE indices, `+0x10` `leakagePwrEquIdx`, `+0x11` `voltDevIdxDefault` from `0x2c(%r12)`, `+0x12` `voltDevIdxIpcVmin` from `0x2d(%r12)`, `+0x13` `dynamicPwrEquIdx`, `+0x38` `vbiosBootVoltageuV`, `+0x3c` `baVminVoltDevIdx`, `+0x3d` `voltDomain`, `+0x3e` `ramAssistType`).

---

## 2. `[D]` PMU Super-Surface Layouts & FBQ RPC Framing (`UNIT_VOLT`, `UNIT_PMGR`, `UNIT_THERM`)

### 2.1 `RM_PMU_BOARDOBJGRP` Super-Header & `BOARDOBJ_GRP_CMD` RPC

- `_nv017941rm` (`.text+0x940eb0`, size `0xd2`): serializes `RM_PMU_BOARDOBJGRP` header (`+0x00 = type`, `+0x01 = flags = 0xff`, `+0x02 = classId`, `+0x04 = objSlots = (objMaxIdx == 0xffff ? 0 : objMaxIdx + 1)`, `+0x06 = 0`).
- `_nv012207rm` (`.text+0x941c80`, size `0x265`): constructs the `0x14`-byte `BOARDOBJ_GRP_CMD` RPC (`mov $0x14,%ecx`) and invokes `_nv052461rm` (`.text+0xa06450`, size `0x3f1`) / `_nv052441rm` (`.text+0xa06a70`, size `0x8fc`) to enqueue on the PMU FBQ with explicit DMEM `scratch_bytes`.

### 2.2 Super-Surface Regions & Unit/Class IDs Verified in `.text`

| Subsystem | Stock Function (`.text`, size) | PMU Unit (`+0xa0`) | Class ID (`+0x03`) | SET Super-Surface Offset | Stride / Region Size |
| --- | --- | --- | --- | --- | --- |
| `VOLT_RAIL` | `_nv060968rm` (`0x9caea0`, `0x2e5`) | `0x0e` (`VOLT`) | `0x12` | `0x1e5770` (status `0x1e6da0`) | `0x60` / `0x610` |
| `VOLT_DEVICE` | `_nv060941rm` (`0x9d0340`, `0x3de`) | `0x0e` (`VOLT`) | `0x13` | `0x1e4b50` | `0x40` / `0x810` |
| `VOLT_POLICY` | `_nv060945rm` (`0x9d4410`, `0x3b4`) | `0x0e` (`VOLT`) | `0x14` | `0x1e5360` (status `0x1e6190`) | `0x30` / `0x410` |
| `PWR_CHANNEL` | `_nv053437rm` (`0x953a50`, `0x335`) | `0x18` (`PMGR`) | `0x27` | `0x132b0` (status `0x235f0`) | — |
| `PWR_EQUATION` | `_nv053467rm` (`0x954cc0`, `0x1ed`) | `0x18` (`PMGR`) | `0x26` | `0x1b0d0` | — |
| `PWR_POLICY` v3x | `_nv053485rm` (`0x95bc20`, `0x31a`) | `0x18` (`PMGR`) | `0x29` | `0x1bcf0` | `0x1e0` (sub-group 0) |
| `THERM_DEVICE` | `_nv059036rm` (`0xa78d70`, `0x24e`) | `0x14` (`THERM`) | `0x22` | `0x3c4b0` | `0x20` / `0x410` |
| `THERM_CHANNEL` | `_nv058901rm` (`0xa74970`, `0x26e`) | `0x14` (`THERM`) | `0x23` | `0x394b0` | `0x30` / `0x3000` (hdr `0x30`) |

### 2.3 `RM_PMU_UNIT_VOLT` & `RM_PMU_UNIT_PMGR` Direct RPCs

| RPC | Stock Function (`.text`, size) | Unit (`+0x01`) | Func (`+0x02`) | Payload Size (`%ecx`) | Dispatch Target |
| --- | --- | --- | --- | --- | --- |
| `VOLT_LOAD` | `_nv060702rm` (`0x9d7220`, `0xd3`) | `0x0e` | `0x03` | `0x10` | `_nv052461rm` |
| `VOLT_RAIL_GET_VOLTAGE` | `_nv060955rm` (`0x9cbb30`, `0x178`) | `0x0e` | `0x04` | `0x18` (`railIdx` @ `+0x14`, `uV` @ `+0x10`) | `_nv052461rm` |
| `VOLT_SET_VOLTAGE` | `_nv060973rm` (`0x9c6060`, `0x17e`) | `0x0e` | `0x05` | `0xd8` (`clientId` @ `+0x10`) | `_nv052461rm` |
| `VOLT_SANITY_CHECK` | `_nv060974rm` (`0x9c5f20`, `0x133`) | `0x0e` | `0x02` | `0xd8` | `_nv052461rm` |
| `PMGR_LOAD` | `_nv051627rm` (`0x94ea90`, `0x17e`) | `0x18` | `0x02` | `0x14` | `_nv052461rm` |
| `PMGR_GPIO_INIT_CFG` | `_nv051622rm` (`0x94efd0`, `0x186`) | `0x18` | `0x08` | `0x294` | `_nv052461rm` |

### 2.4 `PWR_POLICY` v3x Sub-Groups (`_nv013039rm`, `_nv053570rm`, `_nv053495rm`)

- `_nv013039rm` (`.text+0x296400`, size `0x319b`): parses VBIOS `PWR_POLICY` v3x (`296701: sub $0x30,%eax`, header `>= 0x1f`, violation header `>= 0x24`), including all three consecutive sub-groups (`PWR_POLICY`, `PWR_POLICY_RELATIONSHIP`, `PWR_VIOLATION`).
- `_nv053570rm` (`.text+0x980b80`, size `0x169`) and `_nv053495rm` (`.text+0x95a570`, size `0x4b0`): serialize policy limits (`+0x08/+0x0c/+0x10`), `limitArbCurr` (`+0x1c`), `limitArbOutput` (`+0x68`), `0xfe` arbitrator sentinel, and integral control block (`+0xb4`).

---

## 3. `[D]` Hardware `VID0_PWM`, `LDIV`, and `NAFLL` Register Interfaces

### `VID0_PWM_0` / `VID0_PWM_1` Readback (`_nv059252rm`, `.text+0xa883d0`, size `0x14c`)

```text
a88404: cmp    $0x4,%edx                ; RM_PMU_PMGR_PWM_SOURCE_THERM_VID_PWM_0
a8841c: mov    $0x20340,%ecx            ; NV_THERM_VID0_PWM_0
a88421: call   _nv053907rm              ; BAR0 read32
a88426: and    $0xfff,%eax              ; 12-bit PWM period [11:0]
...
a884b7: mov    $0x20344,%ecx            ; NV_THERM_VID0_PWM_1
a884c3: call   _nv053907rm              ; BAR0 read32
a884cf: and    $0xfff,%edx              ; 12-bit PWM duty [11:0]
a884e0: not    %eax
a884e2: shr    $0x1f,%eax               ; done = bit 31 trigger clear
```

- `_nv020461rm` (`.text+0x221320`, size `0xba`): computes derived SYS/HUB `LDIV` register offsets from base `0x1371d0` (`221342: lea 0x1371d0(,%rsi,4),%eax` -> `0x1371d0` `LDIV_0`, `0x1371d8` `LDIV_1`).
- `_nv060155rm` (`.text+0x2c4790`, size `0xa4c`): accesses GPC NAFLL base `0x132a00`.

---

## 4. `[T]` Clean-Room Implementation, Verification Scope & Accepted Fail-Closed Boundaries

The clean-room Rust implementation in PR `#1313` adds and verifies (offline unit tests, host `kernel/gpu.rs` & DMA/ROM bridge suites, EDU guest compile check, and `nvidia_rs.ko` module/codegen gate with `largest_stack <= 1,024 B`):

- VBIOS `BIT 'P'` v2 parsers for `VOLT_RAIL`, `VOLT_DEVICE_PWM`, `VOLT_POLICY`, `PWR_POLICY` v3x (all 3 sub-groups, DCB 4.1 GPIO BALANCE PWM source, checked `numLimitInputs`, and `PROPGAIN` / `TOTAL_GPU` static relationship validation), and `THERM_CHANNEL` (`src/nvidia/src/gpu/gv100_pmu_tables.rs`, `rom_dcb.rs`).
- Exact 580.178.04 `RM_PMU_UNIT_VOLT`, `RM_PMU_UNIT_PMGR`, and `RM_PMU_UNIT_THERM` super-surface & RPC wiring (`src/nvidia/src/gpu/pmu_volt.rs`, `pmu_pmgr.rs`, `pmu_fbq.rs`, `pmu_irq_service.rs`, `src/nvidia/kernel/pmu_bringup.rs`).
- Workstation GV100 P0 boost up to VBIOS boost NDIV (`<= 217` / `1627.5 MHz`) with live NAFLL downclock readback verification before lowering `VID0_PWM`, and persisted Phase 3 clock recovery (`PendingP0Phase3`) across removal and subsequent runtime sessions (`src/nvidia/src/gpu/gv100_p0_boost.rs`, `src/nvidia/kernel/gpu.rs`, `pmu_bringup.rs`).
- **Accepted fail-closed Phase 3 / shared-FBQ boundaries** (documented in [docs/v100-notes.md](../../docs/v100-notes.md#accepted-fail-closed-boundaries-gv100-pmu-volt--p0-recovery)):
  1. **Latched shared-FBQ transport failure:** All PMU RPCs share one FBQ transport; once it latches failed (e.g. timeout or `BIT_HALT`), no secondary recovery transport or speculative PMU reset is attempted — teardown leaves voltage recovery pending and keeps the module pinned rather than falsely claiming restoration.
  2. **Failed deferred Phase 3 PMU/VOLT/PMGR/THERM setup or incomplete Phase 3 clock recovery:** When optional PERF/PMGR upload fails after partial installation, automatic VBIOS voltage scaling is skipped rather than falling back over half-initialized PMU state; when persisted Phase 3 clock recovery cannot verify the live rail (missing/mismatched `expected_pwm` or failed `GET_VOLTAGE`) or confirm all four NAFLLs, `p0_boost` stays conservatively disabled and recovery remains pinned until resolved or retired by a verified hardware cold reset.
  3. **Unrecoverable pre-raise baseline:** Startup refuses to raise the LOGIC rail from a baseline sitting below the board's write floor outside rollback readback tolerance unless restorable.
