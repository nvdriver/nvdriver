# Field report: GSP-RM boots on a GeForce RTX 5070 Ti (GB203)

Status: **observed on physical silicon, 2026-12-10**. Not parity. No CUDA, no NVML, no KMS.

This report documents the first successful `nvidia_rs` GSP-RM boot on a consumer
Blackwell GB203 card and the exact gaps that remain before the card is usable.
It is field evidence, not a parity claim, and not a statement about the merged
GB205 work in #416.

## Host

| Item | Value |
|---|---|
| OS / kernel | Nobara 43, `7.0.5-200.nobara.fc43.x86_64` |
| GPU | `10de:2c05` GeForce RTX 5070 Ti, VBIOS `98.03.58.00.94`, 16 GB, ReBAR enabled |
| Stock driver | `590.48.01` (DKMS), loaded before and after the test |
| Secure Boot | off |
| Session | KDE Wayland behind `plasmalogin.service` |
| CPU / RAM | 11 CPUs, 31 GiB |
| Disk | btrfs on `/dev/sdb3`; `/dev/sda`, `/dev/sdc`, `/dev/sdd` are Windows disks and were not touched |

## What was run

1. `make modules` on `7.0.5`: `nvidia_rs.ko` links; `check_kernel_module.py` passes
   (IBT enforced, largest stack 1008 bytes, 597 data relocations, 0 unresolved).
2. `tools/validate_all.sh --offline`: no failures. `live` is skipped by `--offline`;
   `test_native_compute` skips when the open-gpu-doc compute headers are absent
   (`OPEN_GPU_DOC_COMPUTE`, default
   `analysis/reference/open-gpu-doc/classes/compute`); set that variable to run it.
   Finding: `test_file_cleanup` needs the sanitizer runtimes (`libasan.so.8`,
   `libubsan.so.1`); they are not pulled in by the build dependencies on this
   distro. After `dnf install --nogpgcheck libasan libubsan` the step is green.
3. Live gate (`tools/run_live_control.py` via `validate_all.sh`, run before the
   takeover): PASS — module loaded with an empty `pci_target`, 32- and 64-bit RM
   control roundtrips on `/dev/nvidia-rsctl`, clean unload, card untouched.
4. Graphical session ended (kwin/plasmashell/Xwayland terminated; the login
   manager was stopped), stock modules unloaded, `0000:05:00.0` unbound from
   `nvidia`, bound to `nvidia_rs`.
5. Firmware staged (see below), module loaded as
   `insmod nvidia_rs.ko pci_target=0000:05:00.0 gsp_abi=580`, then
   `/dev/nvidia-rs-rmapi-gpu0` opened once to arm bring-up.

## Firmware

Firmware runs in two stages: the booter/FSP stage loads the GSP-RM image into
WPR2, then the image itself boots. The ga10x path loads
`nvidia/<release>/gsp_ga10x.bin` as that image (`0x4783000` bytes reported by
the loader); `nvidia/gb202/gsp/bootloader-580.bin` and `fmc-580.bin` are the
FSP/FMC files that the separate `gsp_bringup` resolver asks for. Until those
files were staged, the default `gsp_abi=620` stopped with `-ENOENT`; after
staging all three, both settings boot:

- `gsp_abi=580`: `GSP-RM up` result `50a` (and `506` on one retry);
- `gsp_abi=620`: `GSP-RM up` result `50b` (and `508` on one retry).

The ga10x runtime logs that it does not read `gsp_abi` at all --
`ga10x: GSP-RM 580 (gsp_abi is for gsp_bringup's path, not this one;
driver_version picks 580.178.04 or 580.196.07)` -- so on this path
`driver_version`, not `gsp_abi`, selects the image release. All runs used
`gsp_ga10x.bin` (`0x4783000` bytes reported by the loader).

Neither ships with the 590 package. Both were extracted from
`NVIDIA-Linux-x86_64-580.178.04.run`:

- `/lib/firmware/nvidia/580.178.04/gsp_ga10x.bin` (75028464 bytes, from the .run)
- `/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin` (30483544 bytes, from the .run)
- `/lib/firmware/nvidia/gb202/gsp/bootloader-580.bin` (217196 bytes,
  sha256 `462a0e0941f151a1…`), extracted with

  ```sh
  sudo python3 tools/extract_gsp_boot_ucode.py \
      --rm-object /tmp/nv580/kernel-open/nvidia/nv-kernel.o_binary \
      --chip gb202 --out-dir /lib/firmware/nvidia
  ```

  (the tool writes directly under `/lib/firmware/nvidia`, so it needs root;
  extracting to a user directory and copying the files in with `sudo` also
  works).

- `/lib/firmware/nvidia/gb202/gsp/fmc-580.bin` (216204 bytes,
  sha256 `343dd4e5e9eb7ed8…`, same command)

## Result

Bring-up reaches and boots GSP-RM on GB203 over the ga10x GSP runtime:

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
(`GSP halted, RISCV_CPUCTL, mailbox 0`). Retries reported `result 506`, `508` and
`50b` instead of `50a`; every run produced dmesg lines with no failure line. The raw logs
stayed on the test host (`dmesg-gb203-gsp-boot.log`, `dmesg-gb203-compat-smi.log`);
the lines above are the boot trail, copied verbatim.

Stock driver was restored afterwards, each module loaded separately:

```sh
sudo modprobe nvidia_drm
sudo modprobe nvidia_modeset
sudo modprobe nvidia_uvm
sudo modprobe nvidia
```

Binding returned to `nvidia` and `nvidia-smi -L` reported the card. At the end of
the session the card was on stock 590.48.01.

## Gaps

1. **`gsp_abi` does not select the image on this path.** The ga10x runtime
   states it ignores `gsp_abi` and picks the release from `driver_version`; the
   per-chip FSP/FMC set under `nvidia/gb202/gsp/` is only what the earlier
   `gsp_bringup` resolution asked for. Both settings boot GB203 here, but which
   of the two the stock 580.178.04 driver uses for GB203 is still open and needs
   REA evidence, not a default.
2. **NVML.** With `compat_chardev_major=Y` and the stock modules unloaded,
   `/proc/driver/nvidia` exists (including `capabilities/mig/{config,monitor}`,
   which the stock 590 driver also exposes on this card) and NVML opens
   `/dev/nvidiactl` and both `nvidia-caps` nodes. It then issues
   `NV_ESC_RM_ALLOC` (`_IOC(0x46, 0x2b, 0x30)`) on descriptor `-1`, gets
   `EBADF`, and reports `Failed to initialize NVML: GPU access blocked by the
   operating system`. One prerequisite was fixable and is fixed on the test
   host only: the stale `/dev/nvidia-caps/nvidia-cap{1,2}` nodes pointed at
   major 238 while the driver registers 239; after recreating them NVML gets
   past the capability probes and fails as above. The next step is the
   `/dev/nvidia0` open/alloc sequence, not the procfs tree. This remains open.
3. **Not tried:** CUDA, UVM, DRM/KMS, Vulkan, suspend/resume, power management.
   None of these were exercised; nothing here supports a parity claim for them.

## Reproduction outline

Rust setup is `docs/INSTALL.md` Step 2 (pinned `1.100.0`, `x86_64-unknown-none`).

```sh
# deps: gcc make clang llvm kernel-devel elfutils-libelf-devel openssl-devel bc
# sanitizer runtimes for the offline gate: libasan libubsan
make modules && sh tools/validate_all.sh --offline
# stage firmware from the 580.178.04 .run (see above)
sudo systemctl stop plasmalogin
# wait until this prints nothing (a stopped login manager needs a moment):
sudo fuser /dev/nvidia* /dev/dri/card0
sudo udevadm settle --timeout=10
sudo udevadm control --stop-exec-queue
# detach the stock module without unloading it; udev must not re-bind it
echo 0000:05:00.0 | sudo tee /sys/bus/pci/drivers/nvidia/unbind
sudo insmod kernel-open/nvidia_rs.ko pci_target=0000:05:00.0 gsp_abi=620
# arm the first open; a timeout cannot release a task stuck in uninterruptible
# kernel sleep, so if this hangs, stop GPU work and power cycle the host
timeout 20 sudo python3 -c 'import os; os.close(os.open("/dev/nvidia-rs-rmapi-gpu0", os.O_RDWR))'
sudo dmesg | tail -40
# restore
sudo rmmod nvidia_rs
echo 0000:05:00.0 | sudo tee /sys/bus/pci/drivers/nvidia/bind
sudo udevadm control --start-exec-queue
sudo systemctl start plasmalogin
```
