# GK208M VBIOS wall — NVRM-470 vs nouveau acquisition analysis (offline REA)

Date: 2026-12-15. Scope: offline only. Nothing was run on the Toshiba target
and no `/dev/nvidia*` was opened on this host. No GPU reset/remove/unbind.

Evidence categories (AGENTS.md §1): `[T]` observed original behavior on
hardware, `[O]` observed in shipped artifact / prior capture files,
`[A]` static analysis (objdump/REA assembly), `[D]` decompile pending,
`[E]` executed offline check this session.

## Headline correction (read first)

The "first-open stall" framing from Dec-05 is **superseded by the same-day
hardware test** in `reports/kepler-470/vbios-wall-test-2026-12-15.md`
(Phase 2, `[T]`): with nouveau blacklisted and stock 470.256.02 loaded on
kernel 6.18.60, a real client open (`nvidia-smi`) **completes first-open**
(`/dev/nvidia0` appears, real UUID, MSI IRQ, 40-bit DMA) and CUDA
memcpy + kernel launch pass — with the expansion-ROM BAR left **disabled**
and no `setpci` at all. Dec-05 mistook the not-yet-initialized GPU object
(no client had opened the device; its sampler only mapped BAR0 via sysfs)
for a stall. `reports/kepler-470/vbios-dump-method.md`'s sentence
"NVRM-470 (as shipped) does not recover from on this machine" is stale and
contradicted by the later Phase-2 log; treat the wall-test log as canonical.

So: **NVRM-470 does support ACPI `_ROM`, and on this Toshiba first-open
succeeds without the ROM BAR.** The remaining `Model: Unknown` /
`Video BIOS: ??.??.??` procfs fields are cosmetic (see §1.5).

## 0. Artifacts

| Artifact | Value |
|---|---|
| Installer | `/run/media/kali/632F-C23C/nv-downloads/NVIDIA-Linux-x86_64-470.256.02.run` |
| Extracted (this session, `--noexec --extract-only`) | `/var/tmp/nv-laptop-build/rea470/extracted/` |
| RM core binary | `extracted/kernel/nvidia/nv-kernel.o_binary`, SHA-256 `f1a669292097e62ae6255cf5a62b5068cd5fe8a4157e5d0c38852d57d5038a43` `[O]` (matches `docs/KEPLER_GK208_PORT.md`) |
| Shipped OS-layer sources | `extracted/kernel/nvidia/nv-acpi.c`, `nv.c`, `os-pci.c`, `common/inc/nv.h`, `nv-reg.h` |
| Built-for-6.18 module | `/var/tmp/nv-laptop-build/stock470-modules/nvidia.ko`, `vermagic=6.18.60-1-lts` `[E]` |
| Assembler slices | `/var/tmp/nv-laptop-build/rea470/dis_*.txt`, full `objdump.txt` |
| Ghidra project | `/var/tmp/nv-laptop-build/rea470/ghidra-proj` (import started this session; auto-analysis still running at write time — decompile confirmations marked `[D]`-pending) |

REA MCP note: `open_binary` on the 40 MB relocatable hit the default
330 s Ghidra startup deadline (`provider_timeout`, retryable). Per
AGENTS.md the shared project was left open/read-only (no `close_binary`).
Assembly-level REA via `objdump -dr` on the same bytes is the evidence
base below; all cited addresses are `nv-kernel.o_binary` `.text` VAs.

## 1. How NVRM-470 acquires the VBIOS on Linux

### 1.1 Call chain (adapter init) `[A]`

```
rm_init_adapter  (0x99b7c0)
  └─ flag bit3(+0x11) clear → _nv000712rm(pNv) @0x99b881   (else _nv000734rm)
       └─ HAL vbios slot: call *(*(pVbios+0x170)+0x180) @0x9a29bd
            = _nv040209rm   (registered at +0x180 by _nv003174rm @0x79eb90)
            └─ source selection state machine (see 1.3)
                 ├─ PRAMIN/device-copy path        @0x1a5099…
                 ├─ ACPI _ROM path: _nv000256rm    @0x1a4f48 (ecx=1)
                 │    └─ chunk loop 0x1000/call @0x1a1c9a…
                 │         └─ call *(*(pGpu+0x1ee8)+0x1a8) @0x1a1ce0
                 │              = _nv033116rm (wrapper, cap len≤0x1000)
                 │                   └─ nv_acpi_rom_method (OS layer, §1.2)
                 └─ PCI ROM BAR path (HAL slots +0x120/+0x128) @0x1a5a60…
       └─ if _nv040209rm fails and GPU+0x2d4f==0:
          print "NVRM: GPU %04x:%02x:%02x.%x: Failed to copy vbios to
          system memory." @0x9a2d73 (rodata vma 0x14652f0), abort init (0x30)
```

- `_nv000712rm` (0x9a1a10, 0x2340 B) is the pre-GSP adapter-init body;
  the vbios-copy failure at `+0x1363` aborts first-open. `[A]`
- The OS function table is filled by `_nv033229rm` (0x9a4f60), called
  from `_nv016174rm` @0x4c36f. Slot `+0x1a8` ← `_nv033116rm`. `[A]`

### 1.2 OS layer: `nv_acpi_rom_method` — exact `_ROM` contract `[O]`+`[E]`

Shipped source `kernel/nvidia/nv-acpi.c:1228-1292` (compiled when
`CONFIG_ACPI`; stub at :1766 only when ACPI disabled):

```c
NV_STATUS nv_acpi_rom_method(nv_state_t *nv, NvU32 *pInData, NvU32 *pOutData)
{
    offset = pInData[0];  length = pInData[1];
    if (!nv_acpi_get_device_handle(nv, &dev_handle)) return NV_ERR_NOT_SUPPORTED;
    if (!dev_handle) return NV_ERR_INVALID_ARGUMENT;
    if (!NV_MAY_SLEEP()) return NV_ERR_NOT_SUPPORTED;
    rom_arg[0] = INTEGER(offset);  rom_arg[1] = INTEGER(length);
    status = acpi_evaluate_object(dev_handle, "_ROM", &input, &output);
    /* success iff BUFFER with buffer.length >= length → memcpy(length) */
}
```

- Object: the **PCI device's own ACPI handle**
  (`DEVICE_ACPI_HANDLE`/`ACPI_HANDLE(nvl->dev)` in
  `nv_acpi_get_device_handle`, nv-acpi.c:89-102) — i.e. whatever ACPI
  device node the kernel bound to `0000:01:00.0`
  (typically `\_SB.PCI0.…PEGx.PEGP`-style; exact Toshiba path not yet
  dumped — see experiment E2). Same handle nouveau uses (§2).
- Method: `_ROM(offset:int, length:int) -> Buffer`, length ≤ 0x1000
  enforced by the RM wrapper `_nv033116rm` (0x9993d0):
  `pInData[1] > 0x1000 → 0x1f`; null args → `0x3d`; else tail-jump with
  `rdi = *(obj+0xb20)` (the `nv_state_t*`). `[A]`
- The 6.18.60-built `nvidia.ko` contains the **real** implementation
  (not the stub): inlined fwnode→ACPI-handle extraction
  (`is_acpi_device_node`, stored handle at `-8(%rbx)`), `NV_MAY_SLEEP`
  check (irq + preempt count), then `acpi_evaluate_object` with the
  `"_ROM"` string. `[E]` So the PXE build's OS layer is functional;
  failure, if any, must come from handle absence or AML behavior.

### 1.3 RM-core source selection `_nv040209rm` (0x1a4be0, 0x1160 B) `[A]`

This is the vbios HAL read entry (slot +0x180). Relevant facts:

- Reads registry string `"vbiosSource"` (via `_nv033291rm`, which in
  this binary is a stub returning `0x56` — string reads unsupported;
  on failure source byte `pVbios+0x15c4 = 2` @0x1a5683). `[A]`
- Reads registry dword `"VbiosFromROM"` @0x1a5a60; if present and
  **nonzero** → skips the ROM-BAR block (`jne 0x1a4f17`); if zero/absent
  → PCI-ROM-BAR read via HAL slots `+0x120` (size) / `+0x128` (copy)
  on object `*(r13+0x68)` @0x1a5a86/0x1a5ac4, success sets
  `pVbios+0x15c4 = 6` @0x1a5a45. `[A]` (slot identities inferred from
  call pattern.)
- ACPI branch prerequisites in the state machine around
  0x1a56a8/0x1a5790/0x1a51c8: `GPU+0xacc` (see §1.4), `pVbios+0x881`,
  `GPU+0xaa8`, `GPU+0xabb`, local flags, and `GPU+0x2d47`. The branch
  that calls the ACPI reader is at 0x1a4f48:
  `_nv000256rm(pGpu, &buf, arg3, ecx=1)`; on success → 0x1a5a10
  (source-finish path). A second caller `_nv021776rm` passes `ecx=0`.
  Full truth table is `[D]`-pending (Ghidra); the assembly shows ACPI
  is tried as one of several sources in a retry loop, **not** gated
  solely by `RMEnableAcpiRom`.
- Signature validation in the device/PRAMIN path: first word must be
  `0xaa55`, `0x4e56`, or `0xbb77` (@0x1a5255/0x1a52b6 region, via the
  16-bit read helper `.text+0x1a079c`). `[A]`
- `_nv000256rm` (0x1a1b60) is the ACPI chunk reader:
  total size from HAL slot `+0x6e0` = constant `0x40000`/`0x80000`
  (`_nv040216rm`/`_nv040217rm` @0x1e69b0/0x1ecca0 — **not** a ROM-BAR
  probe); loop reads ≤0x1000 chunks via table+0x1a8; after chunk 0 it
  calls `_nv040124rm(..., mode 0x26)` to parse the header and cap the
  remaining size; final validate with mode `0x27`. `[A]`
- On total failure `_nv040209rm` returns error → §1.1 abort print.
  The Dec-05 captured dmesg does **not** contain the
  "Failed to copy vbios" line (only 13 NVRM lines captured) `[O]` —
  consistent with first-open never having been triggered, not with a
  failed copy.

### 1.4 Registry gates `[A]`

GPU-constructor registry harvest `_nv023190rm` (0x442b60, registered
by `_nv003116rm`):

- `"RMEnableAcpiRom"` read @0x442c67; on **read success (any value —
  the value is ignored)** sets `GPU+0xacc = 1` @0x442c7e.
- `"RM976975"` nonzero → `GPU+0x2d47 = 1` (@0x442c9c → 0x443768).
- User override mechanism (shipped `nv-reg.h:201-234`):
  `NVreg_RegistryDwords="RMEnableAcpiRom=1"` or per-device
  `NVreg_RegistryDwordsPerDevice="pci=0000:01:00.0;RMEnableAcpiRom=1"`.

### 1.5 Why procfs still shows `Unknown` / `??.??.??` after success `[O]`+`[A]`

`rm_get_vbios_version` (0x99bfc0) pre-fills the output with the
`"??.…"` template (15 B), then issues indirect method `0x20800810`
to obtain version fields, formatting only on success. After the
successful Dec-15 first-open the fields remain `??` `[T]`, so that
method fails (or the fields it reads are not populated from the
ACPI-shadow image) even though init+CUDA work. Cosmetic; do not use
procfs Model/Video BIOS as a first-open success criterion — use
`/dev/nvidia0` existence + UUID + `nvidia-smi -L` instead.

## 2. Nouveau's equivalent path `[O]` (kernel source, cited by file/function)

`nvbios_shadow()` (`drivers/gpu/drm/nouveau/nvkm/subdev/bios/shadow.c`)
scores candidate images and keeps the best. Sources in order:
`OF`, `RAMIN`, `PROM`, `ACPI` (fast), `ACPI` (slow, skip-threshold 4),
`PCIROM` (skip 1), `PLATFORM` (skip 1). Scoring parses the PCIR
header (`nvbios_image()`) and applies the byte checksum
(`nvbios_checksum()`); `require_checksum` sources score 0 on bad sum.

- **ACPI** (`shadowacpi.c`): `acpi_init()` takes
  `ACPI_HANDLE(device->dev)` then `acpi_get_handle(dhandle, "_ROM")`;
  `acpi_read_bios()` evaluates it with `(offset:int, length:int)`
  expecting a Buffer — **identical contract to §1.2**.
  `acpi_read_fast()` over-fetches in >4 KiB units;
  `acpi_read_slow()` reads exactly 0x1000 chunks and stops at the
  first short read. Crucially, nouveau sizes the image from the
  PCIR header after fetching the first 4 KiB (`shadow_fetch` grows
  on demand) — **no total-size pre-probe, no registry gate, ACPI is
  tried unconditionally** (the old Optimus-only gate
  `nouveau_acpi_rom_supported()` was removed upstream in 2014).
- **PROM** (`shadowrom.c`): reads PRAMIN window `0x300000+i` as
  dwords, bracketed by `nvkm_pci_rom_shadow(pci, …)`
  (`nvkm/subdev/pci/base.c`: toggles bit 0 of the NVIDIA PCI-config
  register at `cfg.addr+0x50`).
- **PCIROM** (`shadowpci.c`): `pci_enable_rom()` + `pci_map_rom()`,
  bounded by the BAR size. **PLATFORM**: `pdev->rom`/`romlen` from
  firmware-populated resources, `ioremap`ed directly.

### Difference vs NVRM-470 (the pinpoint)

| Aspect | Nouveau | NVRM-470 |
|---|---|---|
| ACPI `_ROM` object/args | PCI-dev ACPI handle, `_ROM(int,int)→Buffer` | **Same** |
| Gating | None (score-based trial of all sources) | Source-selection state machine in `_nv040209rm`; `RMEnableAcpiRom`→`GPU+0xacc` is one input, value-ignored presence flag |
| Size discovery | PCIR header after first fetch | Constant max (256/512 KiB) + header parse after chunk 0 — also not ROM-BAR-dependent |
| Chunk size | fast: >4 KiB; slow: 4 KiB | ≤4 KiB (wrapper-enforced) |
| Validation | PCIR parse + checksum scoring | Signature words (0xaa55/0x4e56/0xbb77) in one path; `_nv040124rm` header parse modes 0x26/0x27 |
| On failure | Try next source; error only if all score 0 | "Failed to copy vbios…" + abort adapter init |

Net: there is **no contract mismatch**. Both evaluate the same
method on the same handle with the same arguments. NVRM's extra
machinery (gates, source byte, registry keys) can route *away* from
ACPI on some configs, but on this Toshiba (Dec-15 `[T]`) first-open
completes with the ROM BAR disabled, so the routed-to source —
ACPI `_ROM` or PRAMIN copy — works. Attribution between those two
is the one remaining unknown (E2/E3 below).

## 3. Toshiba GK208M specifics

- PCI expansion ROM BAR (`f7000000`, 512 KiB): reads 0 bytes /
  `EINVAL` even when enabled via `setpci 0x30` — Dec-05 and Dec-15
  `[T]`. Userspace write to sysfs `rom` also `EINVAL` `[T]`.
  ROM-BAR route is dead from userspace; do not retry sysfs/setpci.
- Nouveau binds and reports `bios: version 80.28.22.00.2d` `[T]`
  (Dec-15 Phase 1). Which nouveau source won was **not** logged at
  default level (no "using image from …" capture) — ACPI attribution
  for nouveau on this unit is inference `[A]`, not yet `[T]`.
- Dumped VBIOS verified on host this session `[E]`:
  `/home/kali/pxe-rescue/captures/gk208m-vbios.rom`
  = `reports/kepler-470/gk208m-e2045-vbios.rom`, 61440 B,
  SHA-256 `4c31479b…45ef6`, signature `55 AA`, PCIR ptr `0x0190`,
  vendor/device `10de:1292`, PCIR image 58368 B (114×512),
  **byte-sum mod 256 = 0** (checksum valid), version string
  `80.28.22.00.2D` at 0xdf. This satisfies both nouveau's and
  NVRM's signature/checksum expectations.
- NVRM first-open + CUDA pass on 6.18.60 with BAR disabled `[T]`
  (wall-test Phase 2: `CUDA_SMOKE_PASS`, `CUDA_KERNEL_PASS`).

## 4. Ranked experiment plan for the hardware agent

All commands: foreground, own `timeout`, one at a time; check taint/D-state
before/after per AGENTS.md §2. **Never** unbind nouveau, never
sysfs reset/remove, never write the ROM BAR from userspace (proven EINVAL).

### E0 — VBIOS dump (DONE `[T]`) — keep as reference image
`cat /sys/kernel/debug/dri/0/vbios.rom` under nouveau (see
`reports/kepler-470/vbios-dump-method.md`). Already verified (§3).

### E1 — First-open trigger (DONE `[T]`) — the actual "fix"
Boot `:nvws` (nouveau blacklisted, 470 autoloads), then:
```
timeout 8 /opt/nvidia-470.256.02/bin/nvidia-smi -L   # soname links per wall-test log
timeout 8 nvidia-smi -L
cat /proc/driver/nvidia/gpus/0000:01:00.0/information
```
Expected (observed): `/dev/nvidia0` appears, real UUID, CUDA works;
Model/Video BIOS may stay `Unknown`/`??` — cosmetic (§1.5).

### E2 — Attribute the source (nouveau + firmware, read-only) — NEXT
1. Nouveau controls (one boot each, timeout-guarded):
   ```
   nouveau.config=NvBios=ACPI     # expect bind + version line if _ROM works standalone
   nouveau.config=NvBios=PROM     # expect fail/no-bind if PRAMIN empty
   nouveau.config=NvBios=PCIROM   # expect fail (BAR dead)
   nouveau.config=NvBios=PLATFORM # expect fail (pdev->rom empty)
   ```
   Kernel-param form on target: prepend to the rescue cmdline.
   Pass criterion: ACPI-only boot binds ⇒ Toshiba `_ROM` contract
   works exactly as in §1.2/§2. Record dmesg per boot.
2. Dump the AML (read-only, nouveau or rescue shell):
   ```
   timeout 30 acpidump -b            # or: cat /sys/firmware/acpi/tables/DSDT
   timeout 30 iasl -d dsdt.dat        # if iasl present; else strings/grep _ROM
   grep -A40 "_ROM" dsdt.dsl         # record full object path + Method arg semantics
   ls -l /sys/bus/pci/devices/0000:01:00.0/firmware_node/ 2>/dev/null
   ```
   Expected: `_ROM` under the PEGP device node for 01:00.0; note
   whether it clamps length to 0x1000 (common) — NVRM already
   requests ≤0x1000, nouveau-slow too, so either is safe.

### E3 — NVRM source attribution via registry forcing (stock 470, no patch)
Per-device module param at load (PXE cmdline `nvidia.NVreg_RegistryDwordsPerDevice=…`
or modprobe options in the rescue image — builder-owned):
```
# (a) force ACPI-Rom flag (presence semantics, §1.4):
NVreg_RegistryDwordsPerDevice="pci=0000:01:00.0;RMEnableAcpiRom=1"
# (b) skip ROM-BAR source (VbiosFromROM nonzero ⇒ 0x1a4f17):
NVreg_RegistryDwordsPerDevice="pci=0000:01:00.0;VbiosFromROM=1"
# (c) both, then (d) deliberately wrong: RMEnableAcpiRom absent (baseline)
```
After each: `timeout 8 nvidia-smi -L`; capture
`dmesg | grep -i "failed to copy vbios"` (must stay absent on success).
Interpretation: success under (b) ⇒ ROM BAR provably not used
(≤0x1000-chunked ACPI/PRAMIN path carried init). If (a) changes
nothing vs baseline, `GPU+0xacc` is not the decisive gate here.
Optional: `timeout 60 nvidia-bug-report.sh --output /root/bug.tar.gz`
and grep for `vbiosSource` in the collected registry/procfs dump.

### E4 — ROM-BAR shadowing (only if E2/E3 contradict §1) — NOT recommended
Userspace writes are `EINVAL` `[T]`; doing this needs a throwaway
kernel helper mapping `f7000000` (or `STRICT_DEVMEM` off + `/dev/mem`,
also `EPERM` `[T]`). Risks: writes to a live device aperture with
unknown decode behavior on this board; the Dec-05 setpci-only test
already showed enable-bit alone yields nothing. Only justified if
firmware `_ROM` were proven broken under NVRM specifically — E2/E3
test exactly that first, read-only.

### E5 — Patching NVRM — NOT needed (last resort, say why)
Not required: stock 470 first-open + CUDA already pass `[T]`.
Patching the closed module would void the "stock" claim, break the
compat-patch audit trail (`reports/kepler-470-kernel-6.12-compat.patch`
scope), and risk the class-and-arch parity work. Revisit only if a
future different-Toshiba/BIOS variant fails E3 *and* E2 shows a
working `_ROM` — then the minimal patch surface is the
`_nv040209rm` gate (`GPU+0xacc` check @0x1a56a8) or the OS-layer
handle fetch, in that order.

## 5. Safety compliance this session

Offline only: installer extraction to `/var/tmp/nv-laptop-build/rea470/`,
objdump/strings/host-side ROM parse, web source reading. No target
contact, no `/dev/nvidia*` opens, no sysfs writes, no reboot.
(Disk note: host `/` reached ~100% during the session — Ghidra
project growth is the likely consumer; clean `rea470/extracted`
after use if space is needed.)

## Appendix — symbol/address index `[A]` (nv-kernel.o_binary)

| Symbol | Addr | Role |
|---|---|---|
| `rm_init_adapter` | 0x99b7c0 | first-open entry; calls `_nv000712rm` @0x99b881 |
| `_nv000712rm` | 0x9a1a10 | adapter init; vbios-copy failure print @0x9a2d73 |
| `_nv040209rm` | 0x1a4be0 | vbios HAL read (slot +0x180); source selection |
| `_nv000256rm` | 0x1a1b60 | ACPI `_ROM` chunk reader (≤0x1000/call) |
| `_nv033116rm` | 0x9993d0 | wrapper → `nv_acpi_rom_method`, len cap 0x1000 |
| `_nv033229rm` | 0x9a4f60 | OS fn-table filler (slot +0x1a8 = wrapper) |
| `_nv023190rm` | 0x442b60 | registry harvest (`RMEnableAcpiRom`→GPU+0xacc) |
| `_nv040216/217rm` | 0x1e69b0/0x1ecca0 | vbios max size 0x40000/0x80000 (HAL +0x6e0) |
| `rm_get_vbios_version` | 0x99bfc0 | procfs Video BIOS (method 0x20800810; `??` default) |
| `nv_acpi_rom_method` | U in RM binary; source `nv-acpi.c:1228` | `_ROM` evaluator (OS layer) |
