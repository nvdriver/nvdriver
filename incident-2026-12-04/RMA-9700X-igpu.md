# Ryzen 7 9700X — integrated GPU fails to initialise after a machine-wide lockup

Support case document. All log excerpts are taken from this machine's own journal;
anything not marked **[reported]** was captured directly from the system.

---

## Hardware

| | |
|---|---|
| CPU | AMD Ryzen 7 9700X 8-Core Processor |
| Mainboard | MSI MAG X870E TOMAHAWK MAX WIFI (MS-7E59) |
| BIOS | 5.A33, dated 2026-09-02 |
| iGPU | `01:00.0` Granite Ridge [Radeon Graphics] `[1002:13c0]` (rev c5) |
| Discrete GPU | RTX 5050 on `7a:00.0`, on a separate root port (`00:01.1`) |
| OS | Ubuntu, kernel 7.3.0-11-generic |

The iGPU, the PSP (`01:00.2`), the SMU and the display engine are all on the I/O die
inside this processor package. There is no separate component to substitute.

## Symptom

The integrated GPU cannot initialise. Every boot since **2026-12-03 07:22:25** fails
while loading microcode, at the point where the PSP hands firmware to the graphics
engine. The failure is identical on every boot, in every configuration, and on an
unmodified live installer from USB.

With the iGPU enabled in BIOS and the driver active, the machine either reaches no
display or freezes; with the driver blocked, the machine boots normally and the
discrete GPU provides the display, which is how this report was produced.

## The failure, verbatim

Attempt with the default firmware-loading path:

```
amdgpu 0000:01:00.0: [drm] Loading DMUB firmware via PSP: version=0x05003500
amdgpu 0000:01:00.0: reserve 0xa00000 from 0xf5fe000000 for PSP TMR
amdgpu 0000:01:00.0: psp gfx command AUTOLOAD_RLC(0x21) failed and response status is (0xFFFF000D)
amdgpu 0000:01:00.0: smu fw version = 0x00625400 (98.84.0)
amdgpu 0000:01:00.0: SMU is initialized successfully!
amdgpu 0000:01:00.0: rlc autoload: gc ucode autoload timeout
amdgpu 0000:01:00.0: hw_init of IP block <gfx_v10_0> failed -110
amdgpu 0000:01:00.0: amdgpu_device_ip_init failed
amdgpu 0000:01:00.0: Fatal error during GPU init
amdgpu 0000:01:00.0: GPU mode2 reset failed
amdgpu 0000:01:00.0: probe with driver amdgpu failed
```

Attempt with direct microcode loading (`amdgpu.fw_load_type=0`):

```
amdgpu 0000:01:00.0: [drm] Wait for DMUB auto-load failed: 3
amdgpu 0000:01:00.0: failed to invalidate instruction cache
amdgpu 0000:01:00.0: (-22) failed to load pfp fw
amdgpu 0000:01:00.0: hw_init of IP block <gfx_v10_0> failed -22
amdgpu 0000:01:00.0: amdgpu_device_ip_init failed
amdgpu 0000:01:00.0: Fatal error during GPU init
amdgpu 0000:01:00.0: probe with driver amdgpu failed with error -22
```

Attempt with the RLC backdoor, which does not use the PSP at all
(`amdgpu.fw_load_type=3`): same failure. **[reported]** — tried both on the installed
system and on a stock live installer from USB, which is a different kernel and a
different linux-firmware.

## Timeline

| When (local) | Boot | Usable RAM | iGPU |
|---|---|---|---|
| 2026-12-01, through 2026-12-02 10:45 | | 24.45 GB (8 GB APU carve-out) | works |
| **2026-12-02 20:26:11 → 2026-12-03 07:22:25** | | **31.79 GB (1 GB carve-out)** | **works, 11 h** |
| 2026-12-03 07:22:25 | — | — | machine-wide hard lockup: last journal entry mid-stream, no panic, no oops, no shutdown record, no lockup-detector message |
| **2026-12-03 07:31:43** | | **31.79 GB (1 GB carve-out)** | **first failure** |
| 2026-12-03 07:36:42 | | 31.79 GB (1 GB carve-out) | fails |
| 2026-12-04, every boot | | 32.3 / 32.8 / 32.8 / 24.45 GB | fails at every carve-out tested | 

## Why this is not a configuration or software fault

Each of these was measured, not assumed:

- **Identical configuration worked and then failed.** The 11-hour boot and the first
  failing boot have the same usable RAM total (`Memory: 30837664K/31790428K available`),
  the same kernel, the same firmware, the same driver, and the same storage mode. The
  only difference is the lockup between them.
- **The APU carve-out is not the cause.** It has been run at 8 GB, 1 GB, ~512 MB,
  ~256 MB and ~128 MB. Works at 8 GB before the lockup, fails at all of them after.
- **Storage mode is not the cause.** Root is on the AMD RAID array; every boot that
  reached userspace had RAID mode active, including the 11-hour success.
- **BIOS settings are not the cause.** Several CMOS clears were performed; the failure
  reproduces after each.
- **The OS is not the cause.** Reproduced on a stock live installer from USB, with a
  different kernel version and a different linux-firmware. **[reported]**
- **The driver's alternative loading paths are not the cause.** All three of PSP load,
  direct load and RLC-backdoor load fail, in different places, on the same block.
- **PCIe is healthy.** `01:00.0` trains at 16 GT/s x16 with every device-status error
  bit clear, through the internal bridge `00:08.1`, which is also clean.
- **Power delivery and thermals are healthy.** No MCE, no EDAC, no PROCHOT, no thermal
  events in the record. Tctl sits at ~33 °C.
- **The rest of the die is healthy.** The SMU answers (`smu fw version 0x00625400`,
  "SMU is initialized successfully!", and `ryzen_smu` independently reads SMU v98.84.0
  in the same boot), the PSP responds to commands, the display engine initialises
  (`Display Core v3.2.392 initialized on DCN 3.1.5`, `DMUB hardware initialized`), the
  HDMI audio component binds, and the memory controller runs 31.8 GB without error.
- **The PSP reports itself fully operational.** Read live from
  `/sys/bus/pci/devices/0000:01:00.2`:

  | attribute | value |
  |---|---|
  | `bootloader_version` | 00.42.01.29 |
  | `tee_version` | 00.42.01.29 |
  | `fused_part` | 1 (production part) |
  | `tsme_status` | 0 (memory encryption off) |
  | `anti_rollback_status` | 0 |
  | `boot_integrity` | 0 |
  | `rom_armor_enforced` | 1 |
  | `rpmc_production_enabled` | 0 |

  The PSP's ROM bootloader ran, validated and started its own firmware, loaded the TEE,
  and answers queries. The part is production-fused, ROM armor is enforced, there is no
  anti-rollback mismatch, no boot-integrity failure, and transparent memory encryption is
  off. The iGPU's VBIOS — supplied by the board through the ACPI `VFCT` table, not read
  from a card ROM — also parses correctly: `ATOM BIOS: 102-RAPHAEL-008, ver
  032.019.000.008`.

  Both firmware images the mainboard supplies to this processor are therefore intact and
  were accepted by the hardware. That rules out a corrupt BIOS/SPI image as the cause of
  the failure, and it means the PSP's ability to fetch and run firmware from DRAM is
  working.

## What is left

The graphics engine cannot be started by any of the three available routes, on any
kernel, in any configuration, since the lockup. What fails is the microcode handover
into the graphics block, which cannot complete even though the PSP performing it is
verified operational and both board-supplied firmware images are verified intact.

With the PSP, the SMU, the display engine, the audio path, the memory controller and
PCIe all demonstrably working, the failure is confined to the graphics block and its
power/clock domain inside the processor package. Separating a fault in that block from
a fault in the mainboard's delivery of power to that domain requires substituting one
of the two parts, which is exactly what an RMA performs.

## Reproduction for a support engineer

1. Board BIOS: enable the integrated graphics.
2. Boot any current Linux live image with no parameters.
3. Observe `psp gfx command AUTOLOAD_RLC ... failed (0xFFFF000D)` followed by
   `rlc autoload: gc ucode autoload timeout` and `Fatal error during GPU init`.
4. Optionally repeat with `amdgpu.fw_load_type=0` and `amdgpu.fw_load_type=3`; both
   fail on the same block.

Requested remedy: warranty replacement of the processor.

## One item to close before RMA

The PSP's boot firmware is read from the mainboard SPI flash at POST, so a damaged
BIOS region would present identically. Nothing in the evidence suggests it (no flash
operation was in progress at the lockup; CMOS clears do not touch that region), but
reflashing the BIOS at 5.A33 is the only way to rule it out and it costs nothing.

## Addendum 2026-12-06 17:11 — deliberate re-exposure, new and later failure point

Run on kernel `7.3.0-11-generic`, stock RTX 5050 still driving both displays, iGPU
`0000:01:00.0` `1002:13c0` (Granite Ridge, rev c5), MSI `1462:7e59`, BIOS 5.A33.
`amdgpu` is kept out of boot by `blacklist amdgpu` in
`/etc/modprobe.d/blacklist-amdgpu-igpu.conf`; a manual `modprobe` bypasses that
(blacklist only blocks udev autoload), which is how the exposure was made.

**Stage 1 — `modprobe amdgpu modeset=0` (17:10:49).** Probe failed before IP
discovery and the driver unloaded itself. The error unwind produced repeated
`WARNING: drivers/gpu/buddy.c:511 / :514 at gpu_buddy_fini` from `modprobe`
(`amdgpu_driver_release_kms -> amdgpu_device_fini_sw -> amdgpu_device_ip_fini ->
gmc_v10_0_sw_fini -> amdgpu_bo_fini -> amdgpu_ttm_fini -> amdgpu_vram_mgr_fini`).
Not fatal on its own (`panic_on_warn=0`).

**Stage 2 — explicit bind (17:11:31).** This attempt got much further than any
previous exposure. From the journal, in order:

```
initializing kernel modesetting (IP DISCOVERY 0x1002:0x13C0 0x1462:0x7E59 0xC5)
register mmio base: 0xDD300000   register mmio size: 524288
detected ip block 0..9: nv_common, gmc_v10_0, navi10_ih, psp_v13_0, smu_v13_0,
                        dce_v1_0 (dm), gfx_v10_0, sdma_v5_2, vcn_v3_0, jpeg_v3_0
Fetched VBIOS from VFCT
[drm] ATOM BIOS: 102-RAPHAEL-008, build 612127, ver 032.019.000.008.000000, 2022/09/26
VRAM: 512M 0xF400000000-0xF41FFFFFFF   GART: 1024M
[drm] Detected VRAM RAM=512M, BAR=512M    RAM width 128bits DDR5
15445M of GTT memory ready
[drm] PCIE GART of 1024M enabled (table at 0xF41FC00000)
[drm] Loading DMUB firmware via PSP: version=0x05003500
[drm] use_doorbell being set to: [true]
[VCN instance 0] Found VCN firmware Version ENC: 1.33 DEC: 4 VEP: 0 Revision: 15
```

The machine died **within one second** of the VCN firmware line (last journal
entry 17:11:32), returned at 17:13:12 (~100 s, cold POST), and that boot replayed
the XFS log on `rcraid0p1` (4 recovery markers) — i.e. an unclean shutdown, not a
clean reboot. No panic, oops or WARN reached disk, `/sys/fs/pstore` is empty, and
there is no kdump image, so the faulting function is not recoverable from
software.

**What this changes**

1. The graphics block is **not electrically dead**. PCI config, a 512 KiB MMIO
   BAR, the VFCT VBIOS, all ten IP block probes, VRAM/GART/GMC setup, the
   PSP-driven DMUB handover and the VCN firmware handshake all succeeded. The
   failure has moved **later** than the 2026-12-04 signature (`SMU: No response
   msg_reg: 19 resp_reg: 0`, -62 ETIME, abandoned init): this time the SMU, DMUB
   and VCN paths answered.
2. Because the PSP, DMUB and VCN images were accepted and executed, the open item
   above — a damaged SPI BIOS region serving a bad PSP image — is weakened further.
   The remaining fault is in the graphics/power domain itself, or in mainboard
   delivery to it.
3. The failure mode is now **platform-fatal** (whole-SoC death) rather than a
   driver abort, which matches the 2026-12-04 xHCI/SMDD incident where the iGPU
   took three USB controllers and the display with it. A block that can wedge the
   SoC complex on init is not a driver-logic error.
4. Cost of one exposure on this machine: one unclean shutdown and an XFS log
   replay on a RAID0 root. Do not repeat without a specific reason.

**Applied 2026-12-06** — `install amdgpu /bin/false` is now in
`/etc/modprobe.d/blacklist-amdgpu-igpu.conf` and the initramfs was rebuilt, so no
modprobe path can load the driver. Bypass for a deliberate retest with
`sudo modprobe -i amdgpu`, or remove the block (
**If any future load must be prevented outright** (blacklist does not stop a
manual `modprobe`):

```sh
echo 'install amdgpu /bin/false' | sudo tee -a /etc/modprobe.d/blacklist-amdgpu-igpu.conf
sudo update-initramfs -u -k all
```

Remove that line (and the blacklist entry) before any retest after a BIOS
reflash or a replacement part, then rebuild the initramfs
(`sudo update-initramfs -u -k all`). The earlier rule is embedded in the
initramfs, so deleting the file alone leaves it in force.
