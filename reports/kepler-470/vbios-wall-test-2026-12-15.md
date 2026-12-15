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

## Phase 2 — stock-470 first-open test (DONE — WALL BREACHED)

Boot entry: `:test470` (nouveau blacklisted, nvidia* allowed → 470
autoloads from extra/). Baseline reproduced: Model Unknown, UUID ????,
no /dev/nvidia*.

Attempts in order (all timeout-guarded, foreground):
1. Copied dumped VBIOS to target RAM (sha256 verified on target).
2. `setpci -s 01:00.0 0x30.l=f7000001` (ROM BAR enable): sysfs rom read
   still EINVAL (63-byte error text); dd write to sysfs rom → EINVAL,
   0 bytes. `/dev/mem` probe → EPERM (STRICT_DEVMEM). ROM-BAR route dead
   via userspace, as on Dec-05.
3. Created soname links on target RAM (`libnvidia-ml.so.1`,
   `libcuda.so.1`, `libnvidia-ptxjitcompiler.so.1`, `libnvidia-compiler.so.1`)
   and ran stock-470 `nvidia-smi` (timeout 8): **first-open completed** —
   `/dev/nvidia0` + `/dev/nvidiactl` appeared, GPU UUID became real
   (`GPU-b48646b0-3c00-39d8-9877-7b621ce719bb`), IRQ 16→39 (MSI),
   DMA 36→40 bits. Model/Video BIOS proc fields remain Unknown/??
   (cosmetic; NVRM does not fill them from the ACPI _ROM shadow).
4. **Controlled reboot without any setpci** (cfg30=f7000000): same result —
   `nvidia-smi -L` alone triggers completion. The ROM-BAR enable was
   irrelevant. Conclusion: NVRM lazy-initializes the GPU object on first
   client open; Dec-05 mistook the not-yet-triggered state for a stall
   (its sampler never opened the device). Evidence:
   `phase2-controlled-nosetpci.txt`, `phase2-firstopen-evidence.txt`.
5. CUDA driver-API smoke (ctypes, on target):
   - memcopy test (`cuda_ctypes_smoke.py`): 1 device, GT 740M,
     2101739520 B total, 1 MiB H2D/D2H round-trip OK → CUDA_SMOKE_PASS.
   - kernel test (`cuda_kernel_smoke.py`, inline PTX JIT via
     cuModuleLoadData + cuLaunchKernel addk): 1024 elements verified →
     **CUDA_KERNEL_PASS** (`cuda-kernel-smoke-pass.txt`).
   - JIT note: PTX JIT needs `LD_LIBRARY_PATH=/opt/nvidia-470.256.02/lib`
     so libcuda finds `libnvidia-ptxjitcompiler.so.1` (soname links now
     baked into the image builder; live image rebuilt with them).

## Final state

Default boot for the laptop = `:nvws` corrected to nouveau-blacklisted
only (470 autoloads, CUDA-ready); `:testnouveau` retained for VBIOS dumps.
No sysfs reset/remove, no nouveau unbind, no BAR0 writes were performed
at any point. Config ROM-BAR bit left as firmware default (disabled)
after reboots.
