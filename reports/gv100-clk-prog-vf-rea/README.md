# GV100 Workstation `CLK_PROG 1.0` Slave Fabric Clocks & Static-NAFLL V/F Guardband REA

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
python3 reports/gv100-clk-prog-vf-rea/verify_clk_prog_vf_rea.py --require-binary
```

(Without `--require-binary`, the verifier exits `0` with a skip notice when `nv-kernel.o_binary` is not present in the checkout.)

For VBIOS `BIT 'P'` (`VOLT_RAIL`, `VOLT_DEVICE_PWM`, `VOLT_POLICY`, `PWR_POLICY v3x`, `THERM_CHANNEL`) and `RM_PMU_UNIT_VOLT` (`0x0e`) RPC derivations, see the companion PR `#1313` report at [reports/gv100-pmu-volt-boost-rea/README.md](../gv100-pmu-volt-boost-rea/README.md).

## Evidence Categories

Following `AGENTS.md §1.3`, evidence categories are kept strictly separate:

- **`[D]` Static disassembly / ELF table inspection** of canonical stock 580.178.04 `nv-kernel.o_binary`.
- **`[O]` Previously observed stock 580 / Quadro GV100 silicon & VBIOS measurements** (`10de:1dba` VBIOS `BIT 'C' +0x0c` `CLK_PROG 1.0` `prog[4]` slave ratios `[XBAR 95%, NVD 90%, SYS 93%]`, `VOLT_DEVICE_PWM` `6,250 uV` quantum, and static-NAFLL `SW_OVERRIDE_NDIV` stability envelope on worst-bin `0x3b` silicon).
- **`[T]` Clean-room Rust implementation, offline unit tests, host `kernel/gpu.rs` tests, EDU guest build, and `nvidia_rs.ko` module/codegen gate** on this branch (no new bare-metal hardware execution is claimed in this report).

---

## 1. `[D]` VBIOS `BIT 'C'` v2 & `CLK_PROG 1.0` Table Parsing

### 1.1 `BIT 'C'` (`0x43`) Version 2 Pointer Table (`_nv037435rm`, `.text+0x2610e0`, size `0x2a68`)

`_nv037435rm` decodes the VBIOS `BIT` token stream, dispatching `BIT 'C'` (`0x43`, `BIT_TOKEN_CLOCK_PTRS`) version `2` into `11` little-endian `u32` table pointers (`.rodata+0x4c4a5d9 = "11d"`):

```text
2612df: cmp    $0x43,%edx               ; BIT_TOKEN_CLOCK_PTRS ('C')
2612f7: cmp    $0x2,%edx                ; version == 2
2612fa: je     2629c0 <_nv037435rm+0x18e0>
...
2629f6: mov    $0x0,%r8                 ; .rodata+0x4c4a5d9 ("11d")
262a0b: call   _nv060179rm              ; biosReadStructure
262a29: mov    0xd4(%rbp),%rax          ; [+0x08]=CLK_DOMAINS, [+0x0c]=CLK_PROG
262a30: mov    %rax,0x374(%r12)         ; OBJVBIOS+0x374/+0x378
262a38: mov    0xdc(%rbp),%rax          ; [+0x10]=CLK_VF_POINTS/NAFLL
262a3f: mov    %rax,0x37c(%r12)
```

Accessor getters read those exact `OBJVBIOS` slots:
- `_nv059986rm` (`.text+0x25ce00`, size `0x4a`): `OBJVBIOS+0x374` (`BIT 'C' +0x08`, `CLK_DOMAINS`).
- `_nv059981rm` (`.text+0x25ce50`, size `0x4a`): `OBJVBIOS+0x378` (`BIT 'C' +0x0c`, `CLK_PROG`).
- `_nv060047rm` (`.text+0x25cea0`, size `0x4a`): `OBJVBIOS+0x37c` (`BIT 'C' +0x10`).

### 1.2 `CLK_PROG` Table Version Dispatch (`_nv000187rm`, `.text+0x272010`, size `0xf5`) & `CLK_PROG 1.0` Parser (`_nv013018rm`, `.text+0x26d720`, size `0x5ad`)

`_nv000187rm` fetches the `BIT 'C' +0x0c` offset via `_nv059981rm`, reads the version byte via `_nv060166rm`, and dispatches version `0x10` (`CLK_PROG 1.0`, Pascal/Volta) to `_nv013018rm` (`.text+0x26d720`) or `0x35` (`CLK_PROG 3.5`) to `_nv013019rm` (`.text+0x26ce20`).

`_nv013018rm` validates and decodes `CLK_PROG 1.0`:
- Header format `.rodata+0x4c4aea5 = "8b"` (`version, headerSize, entrySize, entryCount, slaveEntrySize, slaveEntryCount, vfEntrySize, vfEntryCount`):
  - `headerSize > 7` (`26d7c5: cmp $0x7,%edx`)
  - `entrySize > 4` (`26d7e5: cmp $0x4,%edx`), using `.rodata+0x4c4aeb1 = "1b1w2b"` (`<= 12`) or `.rodata+0x4c4aea8 = "1b1w2b2d"` (`> 12`, including `sourceData`)
  - `slaveEntrySize > 2` (`26d7f4: cmp $0x2,%edx`), `vfEntryCount <= 3` (`26d803: cmp $0x3,%dl`), `vfEntrySize > 1` (`26d813: cmp $0x1,%r8d`)
  - Stores `slaveEntryCount` at `0x9b0(%r14)` and `vfEntryCount` at `0x9b1(%r14)`.
- Entry `flags` byte (`0x50(%rbp)`):
  - `source = (flags >> 4) & 0x7`: `0 = PLL`, `1 = ONE_SRC`, `2 = NAFLL`.
  - `type = flags & 0xf`:
    - `0 -> BOARDOBJ type 0x03` (`CLK_PROG_1X_MASTER_RATIO`): reads `slaveEntryCount` sub-entries via `.rodata+0x4c4aebe = "1b1w"` and packs stride-2 `(clkDomIdx: u8, ratio: u8)` pairs (`26db28: mov %dl,0x44(%rbp,%rcx,2); mov %al,0x45(%rbp,%rcx,2)`).
    - `1 -> BOARDOBJ type 0x04` (`CLK_PROG_1X_MASTER_TABLE`): reads `slaveEntryCount` sub-entries via `"1b1w"` and packs stride-4 `(clkDomIdx: u8, freqMHz & 0x3fff)` entries (`26db81: and $0x3fff,%ax`).
    - `2 -> BOARDOBJ type 0x01` (`CLK_PROG_1X` slave).
  - Constructs each `CLK_PROG` object through `_nv019995rm` (`.text+0x1a6390`, size `0x13d`).

---

## 2. `[D]` `CLK_PROG_1X_MASTER_RATIO` & `MASTER_TABLE` Slave Fabric Scaling Math

### 2.1 Master-to-Slave Ratio Floor Scaling (`_nv012735rm`, `.text+0x1aaf60`, size `0x153`)

`_nv012735rm` translates a master clock frequency (e.g. `GPC`) to a dependent slave clock domain (`XBAR`, `NVD`, `SYS`) by walking the `0x9b0(%pProgs)` stride-2 `(clkDomIdx, ratio)` entries at `0x130(%pProg)` and computing exact integer floor division `(master_freq * ratio) / 100`:

```text
1aafb0: add    $0x2,%rbx                ; stride = 2 bytes per slave ratio entry
1aafbd: cmp    %al,(%rbx)               ; match slave clkDomIdx (+0x00)
...
1aafe1: movzbl 0x1(%rbx),%edx           ; ratio byte (+0x01, percent 0..=100)
1aafeb: movzwl (%r14),%eax              ; master_freq_mhz
1aafef: imul   %edx,%eax                ; master_freq_mhz * ratio
1aaff2: imul   $0x51eb851f,%rax,%rax    ; exact floor(x / 100):
1aaff9: shr    $0x25,%rax               ;   (x * 0x51eb851f) >> 37
1aaffd: mov    %ax,(%r14)               ; slave_freq_mhz = (master * ratio) / 100
```

- `_nv012742rm` (`.text+0x1aae30`, size `0x7f`): validates slave frequencies against `floor(freqMaxMHz * ratio / 100)` using the exact same `imul $0x51eb851f; shr $0x25` floor division.
- `_nv012738rm` (`.text+0x1aaeb0`, size `0xa4`): inverse slave-to-master translation computes `ceil(slave_freq * 100 / ratio)` (`1aaf0a: imul $0x64,%eax,%eax; lea -0x1(%rcx,%rax,1),%eax; div %ecx`).
- `_nv012736rm` (`.text+0x1ac220`, size `0xff`) and `_nv012743rm` (`.text+0x1ac1b0`, size `0x67`): `CLK_PROG_1X_MASTER_TABLE` stride-4 `(clkDomIdx: u8, freqMHz: u16)` lookup.
- `_nv020730rm` (`.text+0x1a71d0`, size `0x1a6`), `_nv012729rm` (`.text+0x1a74f0`, size `0x158`), `_nv012730rm` (`.text+0x1a7650`, size `0x25f`), and `_nv020729rm` (`.text+0x1a8ce0`, size `0x3ae`): dispatch `CLK_PROG_1X` source `2` (`NAFLL`) through `_nv020627rm` (`.text+0x1cd300`, size `0xc6`) and `_nv020628rm` (`.text+0x1cd3d0`, size `0xe6`) for NAFLL frequency quantization and enumeration.

Because all four GV100 NAFLLs share the same `7.5 MHz/NDIV` frequency step, `P0RailCalibration::slave_ndivs` implements the exact `MASTER_RATIO` floor identity `((gpc_ndiv as u32) * (pct as u32)) / 100`.

---

## 3. `[D]` `RM_PMU_UNIT_CLK` (`0x0d`) Super-Surface, AVFS/NAFLL Architecture & Hardware Registers

### 3.1 `RM_PMU_UNIT_CLK` (`0x0d`) BOARDOBJGRP Super-Surface & RPCs

| Group / RPC | Symbol (`.text`, size) | Unit (`+0xa0`/`+0x01`) | Class / Func | Super-Surface / Payload |
| --- | --- | --- | --- | --- |
| `CLK_DOMAINS` | `_nv019531rm` (`0x1904c0`, `0x1bb`) | `0x0d` | `classId=0x0f` | `SET @ 0x26e570` (`hdr=0x30/ent=0x80/fb=0x7fb0`), `STATUS @ 0x276520` (`0x30/0x20/0x2010`) |
| `CLK_PROGS` | `_nv020005rm` (`0x1a6090`, `0x296`) | `0x0d` | `classId=0x02` | `SET @ 0x7f3f0` (`hdr=0x30/ent=0xb0/fb=0xaf80`), `STATUS @ 0x159280` (`0x30/0x10/0x1020`) |
| `CLK_VF_POINTS` | `_nv020041rm` (`0x1aed50`, `0x36d`) | `0x0d` | `classId=0x05` | `SET @ 0x8a370` (`hdr=0x110/ent=0x20/fb=0x20220`), `STATUS @ 0xb8c50` (`0x110/0xa0/0xa0220`) |
| `CLK_NAFLL_DEVICE` | `_nv019994rm` (`0x1c6d90`, `0x4b2`) | `0x0d` | `classId=0x06` | `SET @ 0x7cfa0` (`hdr=0x20/ent=0xe0/fb=0x1c20`), `STATUS @ 0xab1d0` (`0x70/0xb0/0x1670`) |
| `CLK_ADC_DEVICE` | `_nv020677rm` (`0x1a51c0`, `0x316`) | `0x0d` | `classId=0x07` | `SET @ 0xaa590` (`hdr=0x10/ent=0x20/fb=0x410`) |
| `CLK_LOAD (DOMAIN)` | `_nv012583rm` (`0x1929c0`, `0x15d`) | `0x0d` | `func=0x0a`, `feat=0x05` | `rpc_size=0x20` via `_nv052461rm` |
| `CLK_LOAD (AVFS/NAFLL)` | `_nv020698rm` (`0x1c5f90`, `0x12d`) | `0x0d` | `func=0x0a`, `feat=0x06` | `rpc_size=0x20` via `_nv052461rm` |
| `CLK_PROG RPC` | `_nv012751rm` (`0x1a7cd0`, `0x13e`) | `0x0d` | `func=0x06` | `rpc_size=0x18` via `_nv052461rm` |

Stock RM also exposes these BOARDOBJGRPs via `.rodata` RM control table entries:
- `0x2080901d` (`CLK_PROGS_GET_INFO`, `.rodata+0x4db1c80` -> `_nv057561rm`), `0x20809025` (`CLK_NAFLL_DEVICES_GET_INFO`, `.rodata+0x4db1d40` -> `_nv057536rm`).
- `0x2080b202` (`VOLT_RAILS_GET_STATUS`, `.rodata+0x4db39e0` -> `_nv058693rm`), `0x2080b205` (`VOLT_DEVICES_GET_INFO`, `.rodata+0x4db3a00` -> `_nv058682rm`, reporting the `6,250 uV` `VOLT_DEVICE_PWM` quantum).

### 3.2 GV100 4-Domain Hardware NAFLL `SW_FREQ_REQ` & `SW_OVERRIDE_NDIV` (`_nv020631rm`, `_nv020635rm`, `_nv060155rm`)

`_nv020631rm` (`.text+0x247e40`, size `0x118`) and `_nv020635rm` (`.text+0x249db0`, size `0xf8`) read all four active GV100 NAFLL `SW_FREQ_REQ` registers (`NAFLL_BASE + 0x58`) via `_nv053907rm` and decode the 2-bit `SW_OVERRIDE_NDIV` mode field in bits `[3:2]`:

```text
247ea2: mov    $0x136e58,%ecx           ; NAFLL_SYS  (0x136e00 + 0x58)
247f0e: mov    $0x136458,%ecx           ; NAFLL_XBAR (0x136400 + 0x58)
247f2e: mov    $0x136658,%ecx           ; NAFLL_NVD  (0x136600 + 0x58)
247e75: mov    $0x132a58,%ecx           ; NAFLL_GPC  (0x132a00 + 0x58)
...
247e7f: shr    $0x2,%eax                ; SW_OVERRIDE_NDIV bits [3:2]
247e82: and    $0x3,%eax                ; 0b11 (0x0c) = static NDIV override
```

`_nv060155rm` (`.text+0x2c4790`, size `0xa4c`) accesses `NAFLL_SYS` (`0x136e00`) and `NAFLL_GPC` (`0x132a00`) control registers (`NAFLL_OFF_CTRL = +0x00`), confirming the `+0x58` register offset of `SW_FREQ_REQ`.

### 3.3 Why Static-NAFLL Operation Requires a Dedicated Workstation V/F Guardband (`[D]` + `[O]`)

In stock 580.178.04 (`[D]`), PMU loads `CLK_ADC_DEVICE`, `CLK_NAFLL_DEVICE`, `CLK_VF_POINTS`, and `CLK_LOAD(AVFS)` (`_nv020698rm`), letting each NAFLL's on-die AVFS ADC slow down the clock instantaneously on transient Vdd droop. When clean-room P0 boost instead drives fixed `SW_OVERRIDE_NDIV` (`0x0c`) without AVFS ADC droop slowdown, the clock cannot stretch during transient load steps.

`[O]` Previously observed physical-silicon measurements on Quadro GV100 (`10de:1dba`, including worst-bin `0x3b` silicon) established that:
1. Quadro GV100 VBIOS `BIT 'C' +0x0c` (`CLK_PROG 1.0` `prog[4]`) couples `XBAR`/`NVD`/`SYS` proportionally to `GPC` at `[95%, 90%, 93%]` (kept strictly scoped to validated `10de:1dba` boards; Tesla V100 and TITAN V `10de:1d81` retain `[0, 0, 0]` fixed fabric targets).
2. Under fixed `SW_OVERRIDE_NDIV`, workstation GV100 silicon requires `+115 mV` droop guardband (`VfCurveProfile::WorkstationStaticNafll`: `950.0 mV` at `NDIV <= 172`, `+6.25 mV` / `+1` PWM quantum per NDIV up to `1,000.0 mV` at default `180` = `1350 MHz` and hard ceiling `1,050.0 mV` at `188` = `1410 MHz`), while Tesla V100 remains 100% unchanged on `VfCurveProfile::TeslaV100` (`172..=204`, `750..900.0 mV`).

---

## 4. `[T]` Clean-Room Implementation, Verification Scope & Accepted Fail-Closed Boundaries

The clean-room Rust implementation in PR `#1316` adds and verifies (offline unit tests, host `kernel/gpu.rs` registry tests, native kernel-unit tests, EDU guest build, and `nvidia_rs.ko` module/codegen gate with `largest_stack <= 1,024 B`):

- `VfCurveProfile` (`TeslaV100` vs `WorkstationStaticNafll`) with exact monotonic forward (`required_volt_uv` / `target_volt_uv` / `required_volt_uv_bounded` / `max_ndiv_for_volt_ceiling_capped`) and inverse (`max_gpc_ndiv_for_rail_uv`) checks (`src/nvidia/src/gpu/pmu_volt.rs`).
- Proportional `P0RailCalibration::slave_ndivs` (`QUADRO_GV100_SLAVE_RATIO_PCT = [95, 90, 93]` scoped strictly to `10de:1dba`), `domain_ndiv_caps_for_rail_uv`, `live_naflls_safe_for_rail_uv`, 4-domain NAFLL readback verification before Step 0 PWM lowering, Step 3 `Boosted` reporting, thermal down-ramp voltage drops, and power-cap initial/retried voltage drops, plus calibrated `PendingP0Phase3` (`rail_cal: Option<P0RailCalibration>`) across runtime and BAR0 removal retries (`src/nvidia/src/gpu/gv100_p0_boost.rs`, `src/nvidia/kernel/pmu_bringup.rs`, `src/nvidia/kernel/gpu.rs`).
- Auto-sentinel workstation default (`AUTO_VBIOS_GPC_NDIV = 511` -> `WORKSTATION_DEFAULT_P0_GPC_NDIV = 180` when `override_uv == 0`) preserving explicit numeric overrides (`=190`, `=188`, `=204`, per-BDF map entries) (`src/nvidia/kernel/pmu_bringup.rs`, `kernel-open/nvidia/gpu_owner.c`).
- **Accepted fail-closed boundaries** (documented in [docs/v100-notes.md](../../docs/v100-notes.md#accepted-fail-closed-boundaries-gv100-workstation-slave-clocks--static-nafll-vf)):
  1. **Unverified 4-domain NAFLL readback blocks voltage lowering & retains higher rail:** If any of the four NAFLLs fails readback or remains above its calibrated target during Step 0 down-ramp, Step 3 boost, thermal step-down, or initial/retried power-cap drops, the driver leaves `VID0_PWM` / PMU rail unchanged, flags `boost_dirty` / `SLAVE_CLOCKS_DIRTY_BIT`, and retries clock reconciliation rather than risking undervolted clocks.
  2. **Workstation `188` (`1410 MHz @ 1,050 mV`) static-NAFLL hard ceiling & SKU-only policy selection:** Workstation `WorkstationStaticNafll` policy and `[95, 90, 93]` slave ratios are selected strictly from PCI vendor:device ID (`10de:1dba` / `10de:1d81`), never from sampled boot-rail voltage, and `WorkstationStaticNafll` refuses static clocks above `188` (`1410 MHz`) without active PMU AVFS ADC droop feedback.
  3. **Calibrated Phase 3 retry fail-closed retention:** Persisted `PendingP0Phase3` records carry `rail_cal: Option<P0RailCalibration>` so both runtime session retries and BAR0 removal retries enforce workstation V/F and slave-fabric ceilings; if the restored rail cannot back all four saved domains under `rail_cal`, clocks stay conservatively at their lower safe frequencies and recovery stays pinned until resolved or retired by a cold reset.
