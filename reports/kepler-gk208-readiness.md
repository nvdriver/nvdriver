# GK208M (GT 740M, 10de:1292) readiness of `nvidia_rs` at HEAD 508c1fdc

Target: Toshiba laptop GPU `01:00.0 10de:1292` rev a1, subsystem `1179:fa47`,
nouveau probe word `0x108120a1` (`NVIDIA GK208`), 2048 MiB DDR3.
Tree: branch `feat/open-drm-latest-release-rm-index` @ `508c1fdc` (+ two
source changes in this worktree, §5). No hardware was touched for this report.

Evidence categories (AGENTS.md §1): `[T]` observed on target/host, `[O]`
observed stock-driver behaviour, `[D]` static disassembly/decompile of a
shipped binary, `[A]` analysis of committed evidence, `[E]` emulated/offline
test. Line numbers are current-tree (post-change) unless marked pre-change.

REA method note: REA/Ghidra (`tools.rea.procedure_*`) was attempted on the
extracted 470 binary (SHA-256
`f1a669292097e62ae6255cf5a62b5068cd5fe8a4157e5d0c38852d57d5038a43`, extract
at `/var/tmp/nvkepler-rea470/extract/kernel/nvidia/nv-kernel.o_binary`) and
timed out in Ghidra import/analysis of the 40 MB relocatable
(`provider_timeout`, 330 s startup deadline; second attempt same). The
disassembly below therefore uses REA's objdump-backed tools
(`inspect_with_objdump`, evidence ids cited) plus local `objdump -dr` on
the same file — `[D]`, not Ghidra pseudocode. This limitation does not
affect the exact instruction reads quoted.

## 1. Verdict

`nvidia_rs` is **not ready for GK208M**. At HEAD it refuses the device at
the first Rust gate (§2.1). With the PCI unlock restored (§5.2) it passes
that gate only to fail at chip dispatch / legacy profile selection — there
is no Kepler HAL row, no Kepler legacy profile, no Kepler boot dispatch,
no Kepler firmware loader and no Kepler display bring-up. What exists
today is Kepler *metadata* (arch decode, class IDs, MMU format tag,
display class layout, UVM classes) plus, after this change, Kepler VRAM
sizing at component level. Stock 470.256.02 does drive this exact board
(`[T]` reports/kepler-470 phase2/vbios-wall: first-open completes, CUDA
kernel PASS), so the hardware path exists; the Rust driver does not yet
implement it.

## 2. Per-stage trace: what happens if `nvidia_rs` binds 10de:1292

| Stage | Verdict | Evidence |
|---|---|---|
| PCI id table (kernel-open) | present (generic) | `kernel-open/nvidia/pci_driver.c:1214` — `{vendor 0x10de, device PCI_ANY_ID, class DISPLAY}`; probe fires for 1292. No `MODULE_DEVICE_TABLE` (by design, :1220). |
| PCI admission (Rust) | **missing at HEAD, restored here** | `hardware::LEGACY_KEPLER_PRODUCTS` (`src/nvidia/src/hardware.rs:169`) + `pci_admitted` (:219) + `product` (:178). At HEAD 508c1fdc the unlock was absent (see §4) and `pci_admitted` refused 1292 via `LEGACY` branch 8 (`abi/hardware/pci-blacklist.json`: device 4754 generic + 3 Lenovo rows, branch 8 `[D]`); probe returned `-ENODEV` at `pci_driver.c:163`. |
| Arch decode | present (metadata) | `gpu/chip_arch.rs:121` `from_boot42_arch(0x0e..=0x10)`, `:144` `from_boot0_arch(0x0e0..=0x10f)`; `BootId::decode(0x108120a1,…)` → arch `0x10`, impl `0x8` (test `kepler_boot0_arch_decodes_without_pmc_boot_42`). `profile_for(0x10,8)` returns Kepler profile, B-compute/graphics + A-channel classes `0xa1c0/0xa197/0xa06f`, copy `0xa0b5` (`chip_arch.rs:741` ff., test :1110). |
| Chip tuple dispatch | **missing** | `hardware::CHIPS` is the hash-pinned 580 fixture (113 tuples, `chip_dispatch` `hardware.rs:260`, requires `boot42 != 0` and exact `(arch,impl,soc)`); no `(0x10, 8, 0)` row. The 470 82-row table exists only as analysis fixture `analysis/closed-driver-470/chip-tuples.json` (tuple `(16, 8, 0)` present there `[D]`), deliberately not merged into `abi/hardware/` (KEPLER_FACTS §1.3: appending to the 580 fixture would admit an undrivable card). `legacy_hal::bind_boot*` therefore returns `NOT_SUPPORTED (0x56)` for GK208 (`gpu/legacy_hal.rs:88,112`). |
| BOOT0 / BOOT_42 handling | partial | C probe reads `boot0@0`, `boot1@4`, `boot42@0xa00` and rejects `0xffffffff`/`0xbadf…` (`pci_driver.c:183-192`). Whether `0xa00` (PMC_BOOT_42) exists/reads sanely on GK208 is **unverified `[T]`** — the pre-change `mmu/vram.rs` comment asserted "Kepler has no PMC_BOOT_42" and 470's `_nv026030rm` dispatcher derives `(arch,impl)` from a boot42-*shaped* word it constructs itself (`[D]` KEPLER_FACTS §1.3, reports/kepler-gk208-470-class-and-arch-REA.md §1). `profile_for_pmc_boot` (`legacy_hal.rs:279`) falls back to boot0 when boot42 arch is 0, but has no Kepler profile to return. |
| Legacy chip profile | **missing** | `legacy_hal::chip::ChipId` (`legacy_hal.rs:127`) has no GK10x/GK208 variant; `MAXWELL_PASCAL_PROFILES` starts at GM107 (580 HAL index `0x18`). `profile_for_arch_impl(0x10, 8)` → `None` (:263). |
| VRAM sizing | **was missing; modelled here** | `VramSizing::Kepler` returned `None` at HEAD (`mmu/vram.rs` pre-change :253); now shares the `LocalMemoryRange` arm (:269). Reachability caveat in §3. |
| MMU format selection | partial (tag present, owner missing) | `ArchFamily::Kepler.mmu_format() == Ver1` (`chip_arch.rs:162`), 40-bit VA GART info tested. The V1 page-table implementation is the shared Maxwell1/Kepler format (`uvm/mmu_v1.rs`, KEPLER_FACTS §4 `[S]` 470 UVM source: `uvm_kepler_mmu.c` geometry identical to Maxwell1). But no Kepler `ChipProfile` carries `MmuVersion::V1` into the legacy bring-up, and `rmapi::memory::video_alloc_for_arch` only distinguishes `turing_plus` (`rmapi/memory.rs:3545`) — there is no Kepler allocation arm. |
| Firmware load path | GSP correctly excluded; legacy **missing** | `firmware_capability` arch `0x10` → not supported (`hardware.rs` firmware_capability; `profile_for` GSP fields `None/false`; test `gk208_kepler_profile_refuses_every_gsp_boot_path`). Legacy: `ChipId::firmware_pack_name` knows only `gm20x.fw/gp100.fw/gp10x.fw` (`legacy_hal.rs:165`); no GK20A FECS/GPCCS/PMU loader, no `flcn` GK104 bodies. Image *roles* exist on the host at `/lib/firmware/nvidia/gk20a/{fecs,gpccs}_{inst,data}.bin`, `sw_{ctx,nonctx,bundle_init,method_init}.bin` (`[T]` host fs; linux-firmware, KEPLER_FACTS §6) — the loader path is not wired. |
| Display | metadata present, bring-up **missing** | `DisplayProfile::for_chip(Kepler, 0x10, 8)` → `Evo9270` (`0x9270/0x927d/0x927c`, cursor `0x917a`…) (`gpu/display.rs:99,148`; test :920) matching 470 per-chip display table `[D]` (KEPLER_FACTS §2.6). No Kepler EVO/modeset/DCB bring-up arm consumes it in the kernel path. |
| Engine start / first-open dispatch | **missing** | `nv_rs_gpu_first_open` (`kernel/adapter_start.rs:3105`): GSP? no (`is_pre_gsp`, `gsp_bringup.rs:4416`). Legacy profile? `None` (above). Falls through to the generic GV100-oriented `run_first_open_stages` — wrong generation programming (FIFO/CCSR, GR context, FECS/GPCCS sequences and all 32 Kepler HAL overrides are unported; 580 slot numbering does not carry over, KEPLER_FACTS §3.1 `[D]`). Doc status: `docs/KEPLER_GK208_PORT.md` "Boot dispatch OPEN", "Legacy HAL row OPEN". |
| UVM classes | present (metadata) | `arch_uvm_classes(Kepler) = (0xa06f, 0xa0b5, 0xa0c0, 0)` (`uvm/interface_abi.rs`, test `kepler_uvm_classes_come_from_the_470_uvm_tables`); per-chip GK208 tuple tested (:530). |

## 3. VRAM sizing REA (the bounded win, and its limit)

Verified this session on 470.256.02 `nv-kernel.o_binary` (`[D]`, REA
objdump ev_38935a117f30bf…):

- `_nv030509rm` @ `.text 0x3605f0` (size `0x84`): reads `0x100ce0` via the
  RM reg-read helper (`_nv035988rm`), then
  `magnitude = (raw>>4)&0x3f`, `scale = raw&0xf`,
  `bytes = magnitude << (scale+20)`; if bit 30 set,
  `bytes = bytes/16*15` (shr4, `<<4`−value); stores `bytes−1` to `*out`
  and magnitude/scale to GPU+`0x2910-0x9e8+0x8a8/0x8ac`. Byte-identical to
  `mmu::vram::usable_bytes`.
- Only three `0x100ce0` immediates exist in the whole 470 `.text`: the
  read above, and `_nv031115rm` @ `0x359480` which *writes* `0x100ce0`
  from the same cached fields (`+0x8a8..0x8bc`, incl. upper-range fields).
  No `0x10020c` / `0x100f20c` immediates anywhere `[D]` (objdump grep).
- `_nv030509rm` is installed at HAL slot `0x12e8` by `_nv003073rm`
  (reloc `R_X86_64_32S` at `.text 0x889b18`, the function's only such
  reference). The same slot also gets `_nv030508rm` (`0x1183a4<<20`,
  GA100 tier) and `_nv030507rm` (`mov $0x56; ret` NOT_SUPPORTED stub),
  selected in `_nv003073rm` by feature-word masks on the word at
  `feature+0x10`: `(word>>5)==1` + index∈`0xbe43e` →
  `_nv030509rm`; index∈`0x23e00000` → `_nv030508rm`; else stub path.
  The wrapper at slot `0x12e0`, `_nv030600rm`, tries slot `0x12e8` on one
  branch and an FBPA-CSTATUS sum (slots `+0xc80/+0xc88/+0xc90/+0x918`)
  on others, gated by GPU-object flags — i.e. stock mechanism is
  per-flag, not per-arch-table in any simple sense.
- **Not closed:** which `(group, index)` GK208 carries. The feature
  object is built through NVOC construction (`_nv003545rm` →
  `_nv002491rm(parent, _nv001950rm)` class descriptor `0x34a6d6` `[D]`),
  and the Kepler-specific bus bodies (`busCreateFbSegment_GK104`
  `_nv013792rm` in `_nv003085rm`) are selected in the `(word>>5)==0`
  group by mask `0x1ffb8000` — the same mask that selects the
  `_nv030507rm` stub in `_nv003073rm`'s group-0 path. So GK208's stock
  slot-`0x12e8` body cannot be asserted from the decode alone.

Implementation choice (§5.1): model Kepler through the proven register +
decode, fail-closed. `0x100ce0` is a real, size-bearing register in 470
code on both read and write paths; if it is unprogrammed/invalid on a
given Kepler boot the existing `valid()` + plausibility gates return
`None` — exactly today's behaviour. This claims component-level sizing,
**not** per-chip stock-mechanism parity for GK208 (membership above is
the remaining REA step, §6.2).

## 4. Discrepancy found: PCI unlock claimed DONE but absent at HEAD

`docs/KEPLER_GK208_PORT.md:30` and `reports/honest-limits-2026-12-05-round2.md`
claim `LEGACY_KEPLER_PRODUCTS` + test
`kepler_gk208_gt_740m_unlocked_from_the_470_legacy_branch` are DONE.
`git log -S LEGACY_KEPLER_PRODUCTS` shows they landed in `08bff08f`
("drm: VRAM-backed NVKMS GEM surfaces…", 2026-12-15) and were dropped by
the upstream merge `3c10245e` (merge of `ac1dd0bb`); at HEAD `508c1fdc`
`rg LEGACY_KEPLER_PRODUCTS src/` finds nothing and the test does not
exist. The docs were not updated by the merge. §5.2 restores the unlock
(adapted to the current indexed `pci_admitted`/`product`).

## 5. Implemented in this worktree

### 5.1 `src/nvidia/src/mmu/vram.rs` — Kepler VRAM sizing

- `VramSizing::Kepler` arm removed; Kepler now shares the single
  `LocalMemoryRange` match arm (`usable_bytes(read32(0x100ce0)…)`, :269)
  — decode reused, not copied (§4). Variant + `for_family` mapping kept
  so future stock-mechanism divergence has a home; doc comments state
  the §3 evidence and limits.
- Test `kepler_vram_sizing_reuses_local_memory_range_decode_fail_closed`:
  GK208M 2 GiB vector (`0x2a` → `2<<30`), ECC-bit30 variant, fail-closed
  cases (0, `u32::MAX`, `0xbadf5040`, 8 MiB implausible), and agreement
  with every plausible entry of the existing 580 oracle vector table
  (`vram_size_vectors.rs`, reused — no new table).

### 5.2 `src/nvidia/src/hardware.rs` — restore 0x1292 PCI unlock

- `LEGACY_KEPLER_PRODUCTS` (generic `0x1292`, name/route as in
  `08bff08f`) chained in `product()` after `CMP_UNLOCK_PRODUCTS` and
  checked in `pci_admitted()` alongside it — same pattern, no new body.
- Test-oracle helpers in `stable_indexes_preserve_…` updated to mirror
  (`old_product` chain, `old` admission predicate), plus restored test
  `kepler_gk208_gt_740m_unlocked_from_the_470_legacy_branch` (Toshiba
  `1179:fa47`, generic, Lenovo `0x3675/0x367c/0x3684`, class/vendor
  refusals, `PRODUCTS`-absence, `LEGACY` branch-8 gate).

Scope honesty: 5.2 passes only the first probe gate. With no chip tuple
or legacy profile, first-open still cannot dispatch Kepler (§2). 5.1 is
likewise unreachable from kernel paths until a Kepler profile exists
(`adapter_start` derives family from Maxwell/Pascal `ChipId` only;
`gsp_bringup` fb_size is GSP-only). Both are the documented sequencing
steps 1 and 3 of `docs/KEPLER_GK208_PORT.md`, landed at component level.

Verification (`[E]`, this worktree): `cargo test -p nv-rs-core --lib
vram` 49 passed; `--lib chip_arch` 16 passed; `--lib hardware` 30
passed (incl. both new tests); `--lib kepler` 10 passed;
`rustfmt --check` clean on both touched files. §4 scan on the diff: no
`copy_from_slice/clone_from_slice/.fill(/from_le_bytes/to_le_bytes/
black_box/starts_with/unsafe extern "C"` in added production lines
(string literal in `LEGACY_KEPLER_PRODUCTS` is table data, same shape
as `CMP_UNLOCK_PRODUCTS`; matches in tests excluded per AGENTS.md §4).

## 6. Next steps toward GK208 bring-up (in order)

1. **Boot word provenance (single next step).** REA-close how 470 builds
   the `(arch, impl)` word for Kepler GPU init (the `_nv026030rm`
   dispatcher input) and confirm `[T]` what BAR0 `0xa00` reads on this
   GK208M under nouveau (one-register read by the hardware owner; no
   bind needed). Exact values to match: boot0 `0x108120a1`, arch `0x10`,
   impl `0x8`, soc `0` (`analysis/closed-driver-470/chip-tuples.json`
   tuple `(16, 8, 0)` `[D]`). This decides the `chip_dispatch` key and
   whether the C probe's `0xa00` sanity check (`pci_driver.c:189`)
   needs a Kepler boot0 fallback.
2. **Close VRAM slot membership** (§3): trace the `_nv003545rm`/
   `_nv002491rm` feature-object construction, or Unicorn-emulate
   `_nv003073rm` per `(group,index)` and map GK208's feature word;
   also resolve `_nv030600rm` wrapper flag bytes (`+0x2d4b/+0x2d6e`)
   for Kepler. Until then keep §5.1's fail-closed claim wording.
3. **470 admission design:** separate 470 tuple table (fixture already
   exists with provenance) + dispatch, instead of appending `(0x10,8,0)`
   to the hash-pinned 580 `CHIPS[113]` (`[bool; 113]` slots in
   `legacy_hal.rs:86,111` sized accordingly). Note KEPLER_FACTS §1.3:
   row indices differ between drivers (GM107 row 26 in 470 vs 24 in
   580) — merge tuples, never tables.
4. **Kepler legacy profile:** `ChipId::Gk208` (arch `0x10`, impl `0x8`,
   MMU V1/40-bit, classes `0xa1c0/0xa197/0xa06f/0xa0b5`, CE count 1)
   plus the not-yet-known fields (runlist entry size, max channels,
   fault-buffer class) extracted from 470 HAL bodies with Unicorn
   oracles (the pr-143 slot-22 emulation route); add the
   `adapter_start` first-open Kepler arm before the generic stages.
5. **Legacy firmware loader** for `nvidia/gk20a/` images (FECS/GPCCS
   inst/data, PMU sw_*; host copies `[T]` present) and the `flcn`/
   `fifo`/`sec`/`rc` GK104 bodies (32 slot overrides inventoried in
   KEPLER_FACTS §3 `[D]`).
6. **Display:** wire `Evo9270` profile into modeset/DCB discovery for
   `(0x10, 8)`.

**Single next step:** step 1 — boot-word provenance. It is source-level
REA (no hardware risk), it unblocks steps 3–4 design, and it also
settles whether the C probe at `pci_driver.c:187-192` can even survive
a GK208M bind attempt once PCI admission (§5.2) lets it through.
