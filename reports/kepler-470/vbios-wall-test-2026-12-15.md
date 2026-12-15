# GK208M VBIOS wall — live test log (2026-12-15)

Operator: main agent (hardware subagent twice completed silently with no
artifacts; main agent took over). Target: Toshiba laptop, GK208M
10de:1292, SystemRescue 13.03 kernel 6.18.60-1-lts via PXE.

## Phase 1 — VBIOS dump under nouveau (DONE)

Boot entry: temporary `:testnouveau` label in boot.ipxe (MAC pointed at it,
no blacklists), safe-nvws backup at /home/kali/pxe-rescue/boot.ipxe.safe.bak.

Findings under nouveau (bound, healthy):
- `dmesg`: `nouveau 0000:01:00.0: bios: version 80.28.22.00.2d`
  → nouveau obtained the VBIOS despite Expansion ROM `[disabled]`.
- sysfs rom (`/sys/bus/pci/devices/0000:01:00.0/rom`, 524288-byte file):
  read → `Invalid argument` (0 bytes), both with ROM BAR disabled AND after
  `setpci -s 01:00.0 0x30.l=f7000001` (config restored by reboot).
  Reproduces Dec-05: this Toshiba's PCI ROM aperture yields nothing;
  VBIOS delivery is via ACPI (nouveau shadow uses the ACPI _ROM path).
- **debugfs `/sys/kernel/debug/dri/0/vbios.rom` readable** → dumped to host:
  - File: `/home/kali/pxe-rescue/captures/gk208m-vbios.rom`
  - Size: 61440 bytes (60K), sha256
    `4c31479b2185a6bbcfd1b11171d2ce902c7defea84116a69dc78d60ee3e45ef6`
  - Header: `55 AA` signature, "K7400" OEM, IBM VGA Compatible;
    PCIR data ptr 0x0190 (verify on host).
  - Strings: `GK208 E2045 632 SKU VGA BIOS`,
    `Copyright (C) 1996-2013 NVIDIA Corp.`, `GK208 Board - 20452920`
    → exact Toshiba GT 740M VBIOS. This is the image NVRM-470 cannot find.

## Phase 2 — stock-470 first-open with ROM-BAR shadow attempt (PENDING)

Plan: test470 entry (nouveau blacklisted, nvidia* NOT blacklisted → 470
autoloads). Baseline information file, enable ROM BAR (setpci 0x30 bit0),
check sysfs rom read/write with the dumped image (copy to target RAM via
rsh stdin), re-check information, timeout-8 nvidia-smi attempt
(soname symlink libnvidia-ml.so.1 created on target first). Restore
config bit + safe boot entry afterwards. No sysfs reset/remove, no
nouveau unbind, no BAR0 writes.
