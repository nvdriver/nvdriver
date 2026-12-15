# GK208M VBIOS dump method (saved 2026-12-15)

## The wall

Stock NVIDIA 470.256.02 on the Toshiba GK208M (10de:1292) loads and binds,
but first-open stalls: `/proc/driver/nvidia/gpus/0000:01:00.0/information`
shows `Model: Unknown`, `Video BIOS: ??.??.??`, `GPU UUID: GPU-????...`,
and no `/dev/nvidia*` char devices are created. Root cause (Dec-05 +
reproduced 2026-12-15 on kernel 6.18.60): the PCI expansion-ROM BAR
(`f7000000`, 512K) is disabled and yields nothing even when enabled via
`setpci -s 01:00.0 0x30.l=f7000001` (sysfs `rom` read → EINVAL / 0 bytes).
The VBIOS reaches the OS only through the Toshiba firmware ACPI `_ROM`
method, which nouveau's shadow path uses and NVRM-470 (as shipped) does not
recover from on this machine.

## The method (read-only, no unbind, no reset)

1. PXE-boot the laptop with **nouveau bound**: boot.ipxe `:rescue` or
   `:testnouveau` entry (no `module_blacklist=nouveau`). Wait for ssh via
   `/home/kali/pxe-rescue/rsh`.
2. Confirm `dmesg` shows nouveau bios version
   (`nouveau 0000:01:00.0: bios: version 80.28.22.00.2d`).
3. Pull nouveau's shadow copy from debugfs (host-side):
   `./rsh 'cat /sys/kernel/debug/dri/0/vbios.rom' > gk208m-vbios.rom`
   — or run the repo script `tools/dump_gk208_vbios.sh`, which does the
   checks + verification below automatically.
4. Verify on host: `55 AA` signature, PCIR at header ptr 0x18 (0x0190),
   vendor/device 10de:1292, `GK208 E2045 632 SKU VGA BIOS` string,
   version string `80.28.22.00.2D` at 0xdf.

## Saved artifacts (NOT in /tmp — /tmp was wiped by a host reboot)

| Artifact | Locations |
|---|---|
| VBIOS image (61440 B, sha256 `4c31479b2185a6bbcfd1b11171d2ce902c7defea84116a69dc78d60ee3e45ef6`) | `pxe-rescue/captures/gk208m-vbios.rom`, repo `reports/kepler-470/gk208m-e2045-vbios.rom` |
| Dump script | repo `tools/dump_gk208_vbios.sh` |
| This method | here + repo `reports/kepler-470/vbios-dump-method.md` |
| Test log | `pxe-rescue/captures/vbios-wall-test-2026-12-15.md` |

PCIR image-length field is 114×512=58368 B; debugfs file is 120×512=61440 B
(nouveau shadow size, padded). Use the full 61440-byte file when shadowing.

## Safety

Never unbind nouveau on this laptop (teardown BUGs, wedged PCI lock;
recovery = PXE reboot). Never sysfs-reset/remove the GPU. The dump above
is read-only. Writing the image into the ROM BAR aperture is a separate,
explicit experiment (see vbios-wall-test log Phase 2) — not part of the dump.
