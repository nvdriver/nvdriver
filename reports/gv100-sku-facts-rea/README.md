# GV100 Workstation SKU Facts, ECC Controls, VBIOS BIT, and Display-Fuse REA

## Provenance

All static disassembly (`[D]`) findings in this report were derived directly from the closed-source NVIDIA Linux kernel driver object shipped in 580.178.04:

- **Binary:** `nv-kernel.o_binary` (ELF 64-bit LSB relocatable, x86-64)
- **File size:** `112,677,456` bytes
- **SHA-256:** `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`
- **Relevant ELF sections:**
  - `.text` (`shndx=1`): file offset `0x40`, size `0xe7e864`
  - `.data` (`shndx=3`): file offset `0xe7e8c0`, size `0x19edd0`
  - `.rodata` (`shndx=5`): file offset `0x101d6a0`, size `0x4eb4b20`
  - `.rela.rodata` (`shndx=6`): file offset `0x6a00fd8`, size `0x173f70`

Reproduce all `[D]` assertions with:

```sh
python3 reports/gv100-sku-facts-rea/verify_sku_facts_rea.py --require-binary
```

(Without `--require-binary`, the verifier exits `0` with a skip notice when `nv-kernel.o_binary` is not present in the checkout.)

## Evidence Categories

Following `AGENTS.md §1.3`, evidence categories are kept strictly separate:

- **`[D]` Static disassembly / ELF table inspection** of stock 580.178.04 `nv-kernel.o_binary`.
- **`[O]` Previously recorded stock 580 BAR0 mmiotrace** already checked into this repository (`reports/original-mmiotrace-b3-first/b3-bar0.txt` on Tesla V100 `0000:b3:00.0`).
- **`[T]` Clean-room Rust implementation, offline unit tests, and codegen/module-gate verification** on this branch (no new bare-metal hardware execution is claimed in this report).

---

## 1. `[D]` GV100 PCI Product Table Entries (`.rodata` + `.rela.rodata`)

The 16-byte PCI product descriptor table at `.rodata+0x4df7b10..0x4df7c20` stores `(device_id: u16, subdevice_id: u16, subvendor_id: u16, flags: u16, name_ptr: &str)` and distinguishes workstation SKUs (`0x1dba` Quadro GV100 vs. `0x1dba` / `10de:12eb` TITAN V JHH Special Edition, `0x1d81` TITAN V) from headless datacenter Tesla V100/V100S SKUs:

| `.rodata` offset | `device` | `subdevice` | `subvendor` | Stock product string (`.rodata` target) |
| --- | --- | --- | --- | --- |
| `0x4df7b10` | `0x1d81` | `0x0000` | `0x0000` | `NVIDIA TITAN V` (`0x4ddb60c`) |
| `0x4df7b20` | `0x1db1` | `0x0000` | `0x0000` | `Tesla V100-SXM2-16GB` (`0x4ddb61b`) |
| `0x4df7b40` | `0x1db3` | `0x0000` | `0x0000` | `Tesla V100-FHHL-16GB` (`0x4ddb648`) |
| `0x4df7b50` | `0x1db4` | `0x0000` | `0x0000` | `Tesla V100-PCIE-16GB` (`0x4ddb65d`) |
| `0x4df7b70` | `0x1db5` | `0x0000` | `0x0000` | `Tesla V100-SXM2-32GB` (`0x4ddb68a`) |
| `0x4df7b90` | `0x1db6` | `0x0000` | `0x0000` | `Tesla V100-PCIE-32GB` (`0x4ddb6b7`) |
| `0x4df7ba0` | `0x1db7` | `0x0000` | `0x0000` | `Tesla V100-DGXS-32GB` (`0x4ddb6cc`) |
| `0x4df7bb0` | `0x1db8` | `0x0000` | `0x0000` | `Tesla V100-SXM3-32GB` (`0x4ddb6e1`) |
| `0x4df7bd0` | `0x1dba` | `0x0000` | `0x0000` | `Quadro GV100` (`0x4ddb70d`) |
| `0x4df7be0` | `0x1dba` | `0x12eb` | `0x10de` | `NVIDIA TITAN V JHH Special Edition` (`0x4de37b0`) |
| `0x4df7c10` | `0x1df6` | `0x0000` | `0x0000` | `Tesla V100S-PCIE-32GB` (`0x4ddb73a`) |

---

## 2. `[D]` Display Fuse, PTOP/Floorsweeping Registers, and VBIOS BIT Discovery

### Display-present predicate `_nv030372rm` (`.text+0x5f13e0`, size `0x2a`)

```text
5f13e0: endbr64
5f13e4: sub    $0x8,%rsp
5f13e8: add    $0x4120,%rdi
5f13ef: xor    %r8d,%r8d
5f13f2: xor    %edx,%edx
5f13f4: mov    $0x21c04,%ecx          ; NV_FUSE_STATUS_OPT_DISPLAY
5f13f9: xor    %esi,%esi
5f13fb: call   _nv053907rm            ; BAR0 read32
5f1400: add    $0x8,%rsp
5f1404: not    %eax                   ; bit 0 == 0 => display present
5f1406: and    $0x1,%eax
5f1409: ret
```

Bit 0 of `0x21c04` (`NV_FUSE_STATUS_OPT_DISPLAY`) is inverted (`(~val) & 1`): `0` indicates display hardware is present (Quadro GV100 / TITAN V), `1` indicates display is fused off (headless Tesla V100).

### PTOP / FBPA ECC BAR0 Register Readers (`[D]` + `[O]`)

- `[D]` `_nv018541rm` (`.text+0x139aa0`, size `0xd1`): reads `0x22430` (`NV_PTOP_SCAL_NUM_GPCS`), `0x22438` (`NV_PTOP_SCAL_NUM_FBPS`), and `0x22434` (`NV_PTOP_SCAL_NUM_TPC_PER_GPC`) through `_nv053907rm`.
- `[D]` `_nv030402rm` (`.text+0x5f06a0`, size `0x148`): reads `0x2243c` (`NV_PTOP_SCAL_NUM_FBPAS`) through `_nv053907rm`.
- `[D]` `_nv044322rm` (`.text+0x488150`, size `0xd0`): reads broadcast FBPA ECC status register `0x9a0470` via `_nv053907rm` and extracts bit 6 (`shr $0x6,%eax; and $0x1,%eax`).
- `[D]` `_nv045556rm` (`.text+0x4a9a70`, size `0x66`): reads `0x9a052c` via `_nv053907rm`, masks with fuse bit 0 (`andb $0x1,(%r12)`).
- `[O]` Previously recorded stock 580 Tesla V100 trace (`reports/original-mmiotrace-b3-first/b3-bar0.txt`) observes direct BAR0 reads of `0x21c04 = 0x1` (`NV_FUSE_STATUS_OPT_DISPLAY`, line 203), `0x21c14 = 0x0` (`NV_FUSE_STATUS_OPT_FBIO`, line 37528), `0x9a050c = 0x111` (`NV_PFB_FBPA_ECC_CONTROL`, bit 0 enabled, line 37541), and `0x21c38 = 0x0` (`NV_FUSE_STATUS_OPT_TPC_GPC(0)`, line 166291).

### VBIOS BIT Signature Scanner `_nv000892rm` (`.text+0x25a2a0`, size `0xd6`) & Checksum Validator `_nv000890rm` (`.text+0x260df0`, size `0x71`)

```text
25a2f4: call   _nv060179rm
25a2f9: cmpw   $0xb8ff,0xc(%rbp)      ; bytes 0..2 == 0xff, 0xb8
25a2ff: jne    25a2c0
...
25a314: call   _nv060179rm
25a319: cmpl   $0x544942,0xc(%rbp)    ; bytes 2..6 == "BIT\0"
25a320: jne    25a2c0
25a32f: call   _nv000890rm            ; verify 8-bit header checksum; if != 0, clear and continue scan
```

`_nv000890rm` reads the 1-byte `header_size` at `offset + 8` (`lea 0x8(%rsi),%esi`), sums `header_size` bytes starting at `offset` (`add %eax,%r12d`), and accepts only when `(sum & 0xff) == 0` (`test %r12b,%r12b`), returning `0xffff` otherwise so `_nv000892rm` continues scanning past decoy or malformed BIT signatures.

---

## 3. `[D]` RM Control Table Entries (`.rodata` + `.rela.rodata`)

Each 32-byte RM control descriptor entry has layout `+0x00 = handler`, `+0x10 = cmd`, `+0x14 = param_size`, `+0x18 = class_desc`. All 15 ECC, power-policy, and P-state/VPState controls implemented or updated in PR `#1269` match the stock 580.178.04 table:

| RM Control | Command ID | Param Size | `.rodata` Entry | Stock Handler (`.text`, size) |
| --- | --- | --- | --- | --- |
| `CMD_ECC_GET_STATUS` | `0x2080_012f` | `0x5b8` | `0x4dab920` | `_nv057871rm` (`0xbffe20`, `0x10`) |
| `CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS_INFO` | `0x2080_3404` | `0x2` | `0x4db1140` | `_nv057612rm` (`0x5fbc10`, `0x98`) |
| `CMD_ECC_GET_AGGREGATE_ERROR_COUNTS` | `0x2080_b400` | `0x5a0` | `0x4db3b60` | `_nv057607rm` (`0x5fa6e0`, `0x88`) |
| `CMD_ECC_GET_DETAILED_ERROR_COUNTS` | `0x2080_b402` | `0x38` | `0x4db3ba0` | `_nv057610rm` (`0x5faf90`, `0x293`) |
| `CMD_FB_ECC_GET_ERRORS` | `0xc3e1_0101` | `0x610` | `0x4dab280` | `_nv029277rm` (`0x601090`, `0x1d3`) |
| `CMD_PMGR_PWR_POLICY_GET_INFO` | `0x2080_a618` | `0x21ac` | `0x4db3460` | `_nv058593rm` (`0x958e50`, `0x82`) |
| `CMD_PMGR_PWR_POLICY_GET_CONTROL` | `0x2080_a61a` | `0x1150` | `0x4db34a0` | `_nv058592rm` (`0x959540`, `0x82`) |
| `CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET_CLIENT` | `0x2080_a61d` | `0xc` | `0x4db34e0` | `_nv058596rm` (`0x959e60`, `0x65`) |
| `CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET` | `0x2080_a61f` | `0x8` | `0x4db3500` | `_nv058598rm` (`0x95a140`, `0xbb`) |
| `CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET` | `0x2080_e61e` | `0xc` | `0x4db43e0` | `_nv058597rm` (`0x959ed0`, `0x268`) |
| `CMD_PERF_GET_VIRTUAL_PSTATE_INFO` | `0x2080_a026` | `0x214` | `0x4db2500` | `_nv058431rm` (`0x85f2c0`, `0x5a3`) |
| `CMD_PERF_VPSTATES_GET_INFO` | `0x2080_a0a4` | `0x10744` | `0x4db2ce0` | `_nv058555rm` (`0x877f50`, `0x6a`) |
| `CMD_PERF_VPSTATES_GET_CONTROL` | `0x2080_a0a6` | `0x87a0` | `0x4db2d00` | `_nv058554rm` (`0x8780a0`, `0x6a`) |
| `CMD_PERF_PSTATES_GET_INFO` | `0x2080_a0a7` | `0x3a8c` | `0x4db2d20` | `_nv058503rm` (`0x87ec10`, `0xf1`) |
| `CMD_PERF_PSTATES_GET_STATUS` | `0x2080_a0a8` | `0x4d0c` | `0x4db2d40` | `_nv058504rm` (`0x87ed10`, `0x18b`) |

Key `[D]` handler observations verified directly from disassembly:

- `_nv057612rm` (`0x2080_3404`): zeroes the 2-byte output buffer (`_nv052705rm`), copies `OBJINFOROM+0x1f81` and `OBJINFOROM+0x1f82` into bytes `0..2`, and returns `0x56` (`NV_ERR_NOT_SUPPORTED`) when the ECC/InfoROM object (`gpu+0x22e0`) is absent.
- `_nv057607rm` (`0x2080_b400`): zeroes the `0x5a0`-byte (`1,440`-byte) aggregate error count table (`_nv052705rm`), tail-calls `_nv036948rm`, and returns `0x56` (`NV_ERR_NOT_SUPPORTED`) when `gpu+0x22e0` is absent.
- `_nv029277rm` (`0xc3e1_0101`): services the `0x610`-byte (`1,552`-byte) FB ECC error query on class `0xc3e1`.

---

## 4. `[T]` Clean-Room Implementation & Verification Scope

The clean-room Rust implementation in PR `#1269` adds and verifies (offline unit tests, `hbm_gate --self-check`, QEMU EDU guest build, and `nvidia_rs.ko` module/codegen gate):

- Workstation SKU facts (`Quadro GV100` `0x1dba`, `TITAN V CEO` `10de:12eb`, `TITAN V` `0x1d81`, `Tesla V100S-PCIE-32GB` `0x1df6`), power-limit fallback envelopes, and VBIOS `PWR_POLICY` retargeting (`src/nvidia/src/rmapi/nvml_ctrl.rs`, `gpu.rs`, `hardware.rs`, `vbios_devinit.rs`).
- Checked VBIOS BIT `'i'` ECC capability parsing (live BAR0 128-word sliding cache without caching transient PRI faults, trusted ACPI `_ROM` path, and full-capture pre-PMU path) and per-domain VBIOS P0 clock overlay with GM20x `1,752 MHz` default (`src/nvidia/src/rmapi/nvml_ctrl.rs`, `gpu.rs`).
- Lock-order-safe GV100 FBPA DRAM ECC live polling (`FbpaEccDeltaTracker`, `StagedLiveEccTable` with per-counter coalesced reset/baseline tracking and activation baseline fence), lock-free UVM ECC/GR topology publication (`PendingLiveEccSlots`, `PendingLiveGrFsSlots`), and GPU-scoped lock-free initial display configuration (`PENDING_LIVE_DISPLAY` applied strictly under `nv_rs_rm_api_lock`).
- Non-regressing pre-GSP attach retry (`Node::gpu_needs_attach_registers` / `gpu_attach_registers`) preserving confirmed `display_fuse`, `CeState::Loaded`/`Invalidated`, and per-link `active_nvlink_mask` bits, with ECC-only retry short-circuiting full re-attach.
- HBM2 adaptive ECC backoff and `tools/hbm_gate.py` preflight/restoration ECC preservation (`tests/offline/test_hbm_gate_preflight.py`).
