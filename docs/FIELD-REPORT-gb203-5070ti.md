# Field report: GSP-RM boots on a GeForce RTX 5070 Ti (GB203)

Status: **observed on physical silicon, 2026-12-10**. Not parity. No CUDA, no NVML, no KMS.

This report documents the first successful `nvidia_rs` GSP-RM boot on a consumer
Blackwell GB203 card and the exact gaps that remain before the card is usable.
It is evidence for [#416](https://github.com/nvdriver/nvdriver/issues/416) and
`docs/PARITY_AND_UNLOCKS.md`, not a parity claim.

## Host

| Item | Value |
|---|---|
| OS / kernel | Nobara 43, `7.0.5-200.nobara.fc43.x86_64` |
| GPU | `10de:2c05` GeForce RTX 5070 Ti, VBIOS `98.03.58.00.94`, 16 GB, ReBAR enabled |
| Stock driver | `590.48.01` (DKMS), loaded before and after the test |
| Secure Boot | off |
| Session | KDE Wayland, no display manager (tty login + `startplasma-wayland`) |
| CPU / RAM | 11 CPUs, 31 GiB |
| Disk | btrfs on `/dev/sdb3`; `/dev/sda`, `/dev/sdc`, `/dev/sdd` are Windows disks and were not touched |

## What was run

1. `make modules` on `7.0.5`: `nvidia_rs.ko` links; `check_kernel_module.py` passes
   (IBT enforced, largest stack 1008 bytes, 597 data relocations, 0 unresolved).
2. `tools/validate_all.sh --offline`: 35 PASS, 0 FAIL, 1 SKIP
   (`test_native_compute`, needs a V100). Finding: `test_file_cleanup` needs the
   sanitizer runtimes (`libasan.so.8`, `libubsan.so.1`); they are not pulled in by
   the build dependencies on this distro. After `dnf install --nogpgcheck libasan libubsan`
   the step is green.
3. Live gate (`tools/run_live_control.py` via `validate_all.sh`): PASS — module loaded
   with an empty `pci_target`, 32- and 64-bit RM control roundtrips on
   `/dev/nvidia-rsctl`, clean unload, card untouched.
4. Session stopped (kwin/plasmashell/Xwayland terminated, no display manager),
   stock modules unloaded, `0000:05:00.0` unbound from `nvidia`, bound to `nvidia_rs`.
5. Firmware staged (see below), module loaded as
   `insmod nvidia_rs.ko pci_target=0000:05:00.0 gsp_abi=580`, then
   `/dev/nvidia-rs-rmapi-gpu0` opened once to arm bring-up.

## Firmware

The default `ga10x_gsp=1` path boots the 580 `gsp_ga10x.bin` through the ga10x
runtime and does not read `gsp_abi` (it logs `gsp_abi is for gsp_bringup's path,
not this one`). `ga10x_gsp=0` selects `gsp_bringup`, whose firmware filenames come
from `gsp_ucode` and which is the only path that reads `gsp_abi`: there,
`gsp_abi=620` resolved `nvidia/gb202/gsp/bootloader-580.bin` and `gsp_abi=580`
resolved `nvidia/580.178.04/gsp_ga10x.bin`. Neither file ships with the 590
package. Both were extracted from `NVIDIA-Linux-x86_64-580.178.04.run`:

- `/lib/firmware/nvidia/580.178.04/gsp_ga10x.bin` (75028464 bytes, from the .run)
- `/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin` (30483544 bytes, from the .run)
- `/lib/firmware/nvidia/gb202/gsp/bootloader-580.bin` (217196 bytes,
  sha256 `462a0e0941f151a1…`, `tools/extract_gsp_boot_ucode.py --chip gb202`)
- `/lib/firmware/nvidia/gb202/gsp/fmc-580.bin` (216204 bytes,
  sha256 `343dd4e5e9eb7ed8…`, same tool)

## Result

Bring-up reaches and boots GSP-RM on GB203 over the **GA10x legacy GSP path**:

```
ga10x: GSP-RM up: ms after booter-load, result 50a 0 0 0
ga10x: static info: FB length, heap base, limit, BAR1 root 3faf00000 0 3e5f1ffff 3ebf84000
ga10x: static info: internal client, device, subdevice, engineCaps[0] c2000005 abcd0080 abcd2080 30086202
ga10x: BAR1 window: VRAM 1:1 (bytes, PD1, PD0, root) 10000000 3c6c00000 3c6c03000 3ebf84000
ga10x: GR0 context buffers: main, PM, patch, FECS event 359000 16d00 9000 10000
ga10x: runlists: GR0, CE2, NVDEC0, NVENC0 0 0 9 ffffffffffffffff
ga10x: RUSD buffer linked (DMA address, status, default poll interval ms, 620 shadow) b67e3000 0 1f4 1
```

Open and close of `/dev/nvidia-rs-rmapi-gpu0` succeed; unload halts GSP cleanly
(`GSP halted, RISCV_CPUCTL, mailbox 0`). A second run reported `result 506` instead
of `50a`; both runs completed with no error line in dmesg. Full logs:
[`dmesg-gb203-gsp-boot.log`](../reports/captures/gb203-5070ti/dmesg-gb203-gsp-boot.log)
(33 lines, no failures) and
[`dmesg-gb203-compat-smi.log`](../reports/captures/gb203-5070ti/dmesg-gb203-compat-smi.log).

Stock driver was restored afterwards: `modprobe nvidia_drm nvidia_modeset nvidia_uvm nvidia`,
binding `nvidia`, `nvidia-smi -L` reports the card. At the time of writing the card
is on stock 590.48.01 and healthy.

## Gaps

1. **Wrong GSP family for GB20x.** The driver picks the GA10x legacy path with
   `gsp_abi=580` and the GB20x FSP/FMC path with `gsp_abi=620`. GB203 boots only on
   the former here. Which path 580.178.04 actually uses for GB203 needs REA evidence
   before either default is claimed correct.
2. **NVML/procfs.** `compat_chardev_major=Y` could not take major 195 while stock
   `nvidia` was loaded; after unloading it, `nvidia-smi -L` fails with
   `Failed to initialize NVML: GPU access blocked by the operating system`, and the
   stock module logs `NVRM: failed to initialize procfs.` The driver does not create
   the `/proc/driver/nvidia` tree NVML expects.
3. **Not tried:** CUDA, UVM, DRM/KMS, Vulkan, suspend/resume, power management.
   None of these were exercised; nothing here supports a parity claim for them.

## Reproduction outline

```sh
# deps: gcc make clang llvm kernel-devel elfutils-libelf-devel openssl-devel bc
# Rust 1.100.0 with rustfmt and clippy (rust-toolchain.toml pins it; `make check`
# runs cargo fmt/clippy/test): rustup toolchain install 1.100.0 &&
# rustup component add rustfmt clippy --toolchain 1.100.0
# sanitizer runtimes for the offline gate: libasan libubsan
make modules && sh tools/validate_all.sh --offline
# stage firmware from the 580.178.04 .run (see above)
sudo systemctl stop display-manager 2>/dev/null || true   # no display manager here
# stop the graphical session; run the safe unload procedure in
# docs/GPU_BRINGUP_GUIDE.md (holder check, stop signal) before unloading
# stock modules and unbinding from nvidia
sudo insmod kernel-open/nvidia_rs.ko pci_target=0000:05:00.0 gsp_abi=580
sudo python3 -c 'import os; os.close(os.open("/dev/nvidia-rs-rmapi-gpu0", os.O_RDWR))'
sudo dmesg | tail -40
```
