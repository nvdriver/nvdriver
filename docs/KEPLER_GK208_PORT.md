# Kepler / GK208 (GT 740M) port — implementation status and evidence

Scope: add the Kepler architecture family (NVIDIA legacy 470 branch) so the driver can
admit, identify and bring up the host's only NVIDIA GPU — `01:00.0 10de:1292` rev a1,
Toshiba subsystem `1179:fa47`, probed by nouveau as `NVIDIA GK208 (108120a1)` with
`fb: 2048 MiB DDR3`. Target binary: NVIDIA **470.256.02** `nv-kernel.o_binary`
(SHA-256 `f1a669292097e62ae6255cf5a62b5068cd5fe8a4157e5d0c38852d57d5038a43`,
staged at `/var/tmp/kepler-470.256.02/`; extracted package sources alongside it).

`580.178.04` refuses this device (Kepler is in the legacy 470 branch), so no in-tree
580-derived table covers it; every new fact below comes from the 470 binary itself.

## REA target symbol map (470.256.02 `nv-kernel.o_binary`)

| Fact | Address | How established |
|---|---|---|
| `rm_is_supported_pci_device` | `.text 0x99dd10` | objdump `-dr`: relocates `.rodata+0x1458224` / `+0x1458230` (begin/end of the 24-byte PCI record table at `.rodata+0x1458220`) |
| PCI records for `10de:1292` | `.rodata 0x145fad0` (generic, tag 0) and `.rodata 0x145fae8`, `+0xfb00`, `+0xfb18` (subvendor `0x17aa`, subdevice `0x3675`/`0x367c`/`0x3684`) | byte-read of `.rodata` through `objdump -s`; matches the three Lenovo rows already in `abi/hardware/pci-blacklist.json` |
| 82-row chip table `_nv014453rm` (12-byte `(architecture, implementation, soc)` rows) | `.rodata 0x167a0`, size `0x3d8` | symbol table; row 22 = `(0x10, 0x08, 0)` = **GK208**, row 23 = `(0x10, 0x06, 0)` = GK106, row 24 = `(0x11, 0x07, 0)` = GM107 |
| chip dispatcher `_nv026030rm` | `.text 0x5c40` | selects the row whose `architecture == (boot42 >> 24) & 0x1f` and `implementation == (boot42 >> 20) & 0xf`; prior Unicorn emulation (`target/gk208-native.aZN3tysU/check-gk208-hal.py`) shows row 22 selected for `PMC_BOOT_42 = 0x10800000` |

Because the 580 HAL index space starts at Maxwell (GM107 = `0x18` = 24, the same row
index 24 in the 470 table), **the GK208 HAL index in 470 is 22 (`0x16`)** — the chip
table row index doubles as the HAL slot index, exactly as the 580 table is laid out.

## Gap list status (mirrors `reports/honest-limits-2026-12-05-round2.md` §5)

| Area | Status | Evidence / next step |
|---|---|---|
| PCI admission | **DONE** (`hardware::LEGACY_KEPLER_PRODUCTS` + `pci_admitted` unlock, test `kepler_gk208_gt_740m_unlocked_from_the_470_legacy_branch`) | table decode above; the generic 1292 row carries legacy tag 0, so any subsystem — including the Toshiba `1179:fa47` board — reaches the 470 admitted path |
| Architecture | **DONE for arch/family/profile** — `ArchFamily::Kepler` (appended last, so no `DrmDisplayInfo::family` discriminant moves), `from_boot42_arch(0x10)`, `mmu_format = Ver1` (GMMU format-1 descriptor family), `is_pre_gsp = true`, and a GK208 `ChipProfile` for `profile_for(0x10, 0x8)` whose class IDs are all 470-derived; every other exhaustive `ArchFamily` match has a Kepler arm | `reports/kepler-gk208-470-class-and-arch-REA.md` (chip table byte read + `_nv026030rm` dispatcher + `_nv035877rm`/`_nv037228rm`/`_nv000076rm` for `0xa06f`, `_nv025566rm` for `0xa097`/`0xa0c0`, `_nv020953rm`/`_nv014220rm`/`_nv008841rm` for `0xa0b5`). REA-pending arms (display/media profile, CE count, VRAM sizing) are marked `// REA-pending:` in place |
| Legacy HAL row | **OPEN** — `_nv003112rm` (the HAL interface binder, `.text 0x8aaaa0`) is one giant feature-mask-multiplexed routine; the Runlist/FIFO/GR/display HAL properties for slot 22 still need per-slot emulation emulation-driven extraction (Unicorn oracles, as the Maxwell/Pascal rows in `legacy_hal_original.rs` were) | binder disassembly staged locally; the `_nv02xxxxrm` slot set for chip 22 (`+0x458 _nv021814rm`, `+0x460 _nv021829rm`, `+0x478 _nv022015rm`, `+0x480 _nv022011rm`, `+0x610 _nv022120rm`) is already emulated in the pr-143 research |
| Display/EVO | **OPEN** — Kepler EVO class (NVE0 family), head/SOR counts, register bases, cursor/surface programming and DCB connector discovery for the GK208 | 470 `nvidia-modeset` / EVO tables in the extracted package |
| Boot dispatch | **OPEN** — pre-GSP first-open for Kepler (VBIOS, GR patch, engine bring-up) | `BootId::from_pmc_boot` dispatch in `adapter_start.rs` / `rmapi_engine.rs` needs a Kepler arm |
| VRAM sizing | **MODELLED fail-closed (register proven, chip membership OPEN)** — the Kepler arm in `mmu/vram.rs` now shares the `LocalMemoryRange` arm (`usable_bytes` on `0x100ce0`, valid + plausibility gates); see `reports/kepler-gk208-readiness.md` §3/§5.1 | pr-143 GMMU evidence (`_nv021912rm`/`_nv021916rm`/`_nv021929rm` format-1 descriptors; 64 KiB big page splits 40-bit VA at bit 26 with 128 KiB tables, 128 KiB mode splits at bit 27 with 64 KiB directory + 256 KiB small-page tables). 470 REA: the `_nv030509rm` decode (.text 0x3605f0) reads `0x100ce0` and applies exactly `(raw>>4)&0x3f << ((raw&15)+20)` plus the bit-30 ECC 15/16 adjustment — byte-identical to `usable_bytes` — and `_nv031115rm` writes the same register. The 470 text references neither `0x100f20c` (580's Maxwell tier) nor `0x10020c`. Remaining step is GK208's installer-mask membership in `_nv003073rm` (slot `0x12e8` also has a `0x56` stub and a `0x1183a4` body selected by feature-word masks), so no per-chip stock-mechanism parity is claimed yet |

## Sequencing

1. PCI admission (done) — lets the device pass the first gate.
2. `ArchFamily::Kepler` + GK208 chip profile with the facts above; class IDs from the 470
   class-recognition path (`_nv020953rm` family) before any parity claim.
3. Framebuffer sizing + Kepler GMMU format owner (unlocks `video_alloc` and the DRM
   surface path already ported this round).
4. EVO display core + DCB discovery (the display path this host exercises).
5. Boot dispatch + first-open, then the FIFO/GR HAL rows.

Each step lands with offline oracles only (`tools/check_*_binary.py`-style Unicorn
emulation of the 470 routine or a byte-exact table decode), never a hardware probe.

**Session note (2026-12-06/07):** steps 1 and 2 are landed (see the status table above).
Steps 3–5 were attempted in parallel subagents, but every subagent launch died on provider
HTTP 429 rate limits, so they were taken over inline; the VRAM row advanced to the point
documented above and the remaining REA targets are recorded per row. The 470 HAL pointer
table (referenced by address from `_nv003073rm`, .text 0x889b18 region) is the entry point
for the HAL row's per-slot extraction — the repo's own `ORIGINAL_INTERFACES` route.

## Kepler identification gate (done)

`tools/arch_gate.py` now decodes Kepler identity offline: `--expect-boot0-chip 0x108`
reads the `PMC_BOOT_0` chipset field the way Nouveau does and reports
`{"family": "Kepler", "chipset": "GK208"}` for this host's word `000000` =
`0x108120a1`, and `--expect-arch 0x10` decodes the `PMC_BOOT_42` family for a
`0x10800000` word. Four offline tests in
`tests/offline/test_bench_and_gate_tools.py` cover both decoders, the CLI path and the
mutual-exclusion of the two expectations.

## 470.256.02 kernel modules built for this host's 6.12.118 kernel

The report's capture plan assumed the stock modules build against the prepared kbuild
tree. They did not, out of the box, for three independent reasons. All three are now
fixed, and the **five modules are built**: `nvidia.ko`, `nvidia-modeset.ko`,
`nvidia-drm.ko`, `nvidia-uvm.ko`, `nvidia-peermem.ko`.

The exact diff against a pristine installer re-extraction is
`reports/kepler-470-kernel-6.12-compat.patch` (4 files). It is **not** pristine stock,
and a capture taken with it must be reported as such.

1. **Environment only** — the merged `/var/tmp/kbuild` sysroot pointed NVIDIA's probe
   CFLAGS (`-I$SYSSRC/include`) at a tree where Debian had put nearly all headers in
   the sibling `-common` package, and had no `.config`. Fixed with symlinks
   (`include/linux`, `include/uapi`, `include/acpi`, `include/drm`, `include/xen`,
   `include/vdso`, `include/asm-generic`, `include/video`, `arch/x86/include/uapi`,
   `arch/x86/include/asm`) and `cp /boot/config-6.12.118+deb13-amd64 .config`. The last
   one also unblocks `tools/validate_all.sh`'s kernel-tree discovery.
2. **conftest harness** — 6.12 module CFLAGS make implicit function declarations an
   error, which inverts NVIDIA's function-probe logic and reports *removed* symbols as
   present (`phys_to_dma`, `dma_is_direct`, `acpi_bus_get_device`, `pnv_npu2_init_context`,
   `wait_on_bit_lock` argument count, `NV_DRM_AVAILABLE`). The patch restores the
   pre-6.x probe semantics (`-Wno-error=implicit-function-declaration` on every probe
   compile), includes `<linux/wait_bit.h>` for the `wait_on_bit_lock` probes, and adds a
   `follow_pfnmap` probe for the follow-pfn replacement.
3. **Two vendor API changes** — `drm_mode_config_funcs::output_poll_changed` no longer
   exists (callback guarded out), and the GPL-only `follow_pfnmap_start/end` cannot be
   linked by a proprietary module, so `os_lookup_user_io_memory` reports
   `NV_ERR_NOT_SUPPORTED` on 6.12. That service is not on the display/scanout path;
   `os_lock_user_pages`/`os_unlock_user_pages` keep their non-GPL `get_user_pages` path.

Nothing in the patch touches GPU register programming, EVO display classes, the
framebuffer sizing path or the RM core, so the capture's hardware facts remain the
stock 470 values; the "stock driver" claim itself is qualified.

## VBIOS acquisition on the Toshiba (2026-12-15 REA, offline)

Full analysis: `reports/kepler-470/vbios-acquisition-rea-470.md` (working
copy under `/var/tmp/nv-laptop-build/rea470/` with extracted binary + objdump).
Facts that supersede the Dec-05 "first-open stall" reading in
`reports/kepler-470/gk208m-470-256-02/RESULT.md`:

- NVRM-470 **does** support ACPI `_ROM`: OS layer
  `nv_acpi_rom_method` (`nv-acpi.c:1228`) evaluates `_ROM(offset:int,
  length:int) -> Buffer` on the PCI device's ACPI handle, ≤0x1000 per
  call (wrapper `_nv033116rm`); RM caller `_nv000256rm` via HAL/OS
  table slot +0x1a8, selected by `_nv040209rm` (HAL slot +0x180) from
  `_nv000712rm` in `rm_init_adapter`. Same contract nouveau uses
  (`shadowacpi.c: acpi_init/acpi_read_bios`); the difference is
  NVRM's gated source-selection state machine vs nouveau's
  score-all-sources trial. Registry gate: `RMEnableAcpiRom` presence
  (value ignored) sets `GPU+0xacc` in `_nv023190rm`.
- Live Dec-15 test (`reports/kepler-470/vbios-wall-test-2026-12-15.md`):
  stock 470 first-open **completes** on a client open (`nvidia-smi`)
  with the ROM BAR disabled, and CUDA memcpy/kernel pass. The Dec-05
  `Unknown`/`??` procfs state was the pre-open placeholder
  (`rm_get_vbios_version` default), not a stall; those procfs fields
  stay `??` even after successful init (cosmetic).
- Dumped Toshiba VBIOS (nouveau debugfs, checksum-valid):
  `reports/kepler-470/gk208m-e2045-vbios.rom` (61440 B,
  `GK208 E2045 632 SKU VGA BIOS`, version `80.28.22.00.2D`).
