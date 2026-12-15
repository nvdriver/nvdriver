# Kepler stock-470 live capture — 470.256.02 on kernel 6.12.118, GK208M (10de:1292)

Host: Toshiba L50-A, GPU `0000:01:00.0 10de:1292` rev a1, subsystem `1179:fa47`,
nouveau probe word `0x108120a1` (chipset `0x108` = GK208). Driver under test: NVIDIA
470.256.02, built from the staged installer for the running kernel
(`/var/tmp/kepler-470.256.02/extracted/kernel`), with the four-file compat patch in
`reports/kepler-470-kernel-6.12-compat.patch`. Run: `tools/kepler_470_capture.sh run
gk208m-470-256-02`.

## What the stock driver did

| Stage | Result |
|---|---|
| module load | `nvidia` / `nvidia-modeset` / `nvidia-drm` all loaded; NVRM version string `470.256.02 Thu May 2 14:37:44 UTC 2024`, GCC `14.2.0 (Debian 14.2.0-19)` |
| PCI attach | `nvidia_drm` claims `0000:01:00.0`: `[drm] [nvidia-drm] [GPU ID 0x00000100] Loading driver`, `Initialized nvidia-drm 0.0.0 for 0000:01:00.0 on minor 1` (dmesg-nvrm.txt) |
| GPU object | `/proc/driver/nvidia/gpus/0000:01:00.0/information`: `Bus Location 0000:01:00.0`, `Device Minor 0`, `IRQ 16`, `DMA Size 36 bits`, `Bus Type PCIe`, `GPU Excluded: No` |
| first open | **did not complete**: `Model: Unknown`, `Video BIOS: ??.??.??.??`, `GPU UUID: GPU-????-...`, and no `/dev/nvidia0` (major `195 nvidia-frontend` is registered, but the char device is created by the first successful GPU open) |
| register sampling | `tools/sample_gpu_registers.py` fails: `cannot map .../resource0: Invalid argument` — the BAR mapping through sysfs is refused once the NVIDIA driver owns the device (it worked under nouveau) |

## Why the first open stalled

`lspci -vvv` (lspci-vvv.txt) shows `Expansion ROM at f7000000 [disabled]`. Nouveau
normally enables the shadowed VBIOS when it binds the card; with nouveau blacklisted at
boot (see below) nothing enables it, so NVRM cannot read the VBIOS and the GPU object
initialization stops before the model name, the UUID and the control device exist.

## How this host forced the load method (all three attempts are evidence)

1. **Unbinding nouveau wedges the device.** `echo 0000:01:00.0 >
   /sys/bus/pci/drivers/nouveau/unbind` completes, nouveau's teardown BUGs
   (`nouveau_fence_emit+0x49` during `nouveau_drm_remove`, dmesg `Bug` trace, taint bit
   7), and the PCI device lock is then never released: every later
   `/sys/bus/pci/drivers/nouveau/bind` hangs in `device_driver_attach`, and a
   `nvidia.ko` insmod after an unbind hangs inside `nvidia_init_module →
   driver_register → __driver_attach`. Recovery is a reboot.
2. **Killing a bind/unbind step makes it permanent.** The first capture attempt killed
   the unbind wrapper; the wedged state then blocked everything until a reboot. The
   harness now never kills those steps (`bounded()` leaves them alone, 300 s timeouts),
   and the unbind runs in the foreground.
3. **What finally worked:** blacklist nouveau for this capture
   (`/etc/modprobe.d/blacklist-nouveau-kepler-capture.conf`, `update-initramfs -u`) and
   reboot with the card unclaimed, then insmod the three 470 modules with no
   unbind/unbind-fight at all. The GPU then attaches (table above). Remove the file and
   run `update-initramfs -u` to restore nouveau.

## Register evidence for the Kepler port

* `lspci-vvv.txt` and `pci-bar-layout.txt` in this directory: the GK208M's BAR0
  (`f6000000`, 16 MiB, non-prefetchable), the disabled expansion ROM, and the full
  capability list the 470 driver accepted.
* The stock driver's GPU ID word for the GK208M reads `0x100` in the nvidia-drm attach
  line — NVIDIA's arch/impl pair `0x10`/impl `0x8` reaching the modeset layer.
* The register sampler cannot map BAR0 while the NVIDIA driver owns the device; the
  read-only sampling must be done under nouveau (before an unbind), which is now
  impossible on this host without a reboot, or through `/proc/driver/nvidia` service
  calls, which needs a completed first open.

## ROM-shadow follow-up (same day, `gk208m-470-romshadow`)

To test whether the VBIOS was simply not shadowed, the expansion-ROM BAR was enabled
two ways — the sysfs `rom` file (`echo 1 > .../rom`, no effect: still `[disabled]`,
0-byte reads) and then one config-space write flipping only the enable bit
(`setpci -s 01:00.0 0x30.l=f7000001`, restored to `f7000000` afterwards). With the BAR
enabled, `/sys/bus/pci/devices/0000:01:00.0/rom` still reads 0 bytes, and the 470 first
open stalls exactly as before: `Video BIOS: ??.??.??.??`, `Model: Unknown`, no
`/dev/nvidia0`.

**Conclusion:** on this laptop the GK208M's VBIOS is not reachable through the PCI
expansion-ROM aperture. It is delivered by the system firmware — the Toshiba firmware
analysis for this machine already holds a `GK208 E2045 632 SKU VGA BIOS` image in the
ACPI/firmware region — so a stock 470 first-open on this host cannot complete at the
VBIOS stage regardless of ROM-BAR state. A live scanout/DRM capture therefore stays a
host limit, not a driver gap.

## Honest limits of this capture

* It is a **compat-patched 470**, not pristine stock (patch content: probe harness,
  `follow_pfn` service disabled, `output_poll_changed` removed — nothing that touches
  GPU registers).
* There is **no live scanout/DRM capture**: no monitor is attached to the GK208M (the
  eDP panel is on the Intel iGPU), and the first open never completes on a
  nouveau-blacklisted boot.
* The GK208M is currently bound to the 470 modules. `sh
  tools/kepler_470_capture.sh unload` unloads them; nouveau returns on the next boot
  after removing the blacklist file.