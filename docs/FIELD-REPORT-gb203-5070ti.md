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
2. `tools/validate_all.sh --offline`: no failures. `live` is skipped by `--offline`,
   and `test_native_compute` skips without a V100 (see `tools/validate_all.sh`).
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

Two GSP firmware layouts are involved, selected by `gsp_abi`:

- `gsp_abi=580` resolved `nvidia/580.178.04/gsp_ga10x.bin` and booted;
- `gsp_abi=620` (the default) resolved `nvidia/gb202/gsp/bootloader-580.bin`
  and failed with `-ENOENT` before staging. That path was not retried after
  staging, so this report does **not** say which layout 580.178.04 itself uses
  for GB203; that needs REA evidence.

Neither ships with the 590 package. Both were extracted from
`NVIDIA-Linux-x86_64-580.178.04.run`:

- `/lib/firmware/nvidia/580.178.04/gsp_ga10x.bin` (75028464 bytes, from the .run)
- `/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin` (30483544 bytes, from the .run)
- `/lib/firmware/nvidia/gb202/gsp/bootloader-580.bin` (217196 bytes,
  sha256 `462a0e0941f151a1…`), extracted with

  ```sh
  python3 tools/extract_gsp_boot_ucode.py \
      --rm-object /tmp/nv580/kernel-open/nvidia/nv-kernel.o_binary \
      --chip gb202 --out-dir /lib/firmware/nvidia
  ```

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
(`GSP halted, RISCV_CPUCTL, mailbox 0`). A second run reported `result 506` instead
of `50a`; both runs produced 33 dmesg lines with no failure line. The raw logs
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

1. **Which GSP layout GB203 should use.** The runtime booted GB203 with the
   shared `gsp_ga10x.bin`, while `gsp_abi=620` expects the per-chip FSP set
   under `nvidia/gb202/gsp/`. The FSP set exists in the tree but was not staged
   during this run, so the FSP boot for GB203 is untested here. Stock parity for
   this choice needs REA evidence, not a default.
2. **NVML/procfs.** `compat_chardev_major=Y` could not take major 195 while stock
   `nvidia` was loaded; after unloading it, `nvidia-smi -L` failed with
   `Failed to initialize NVML: GPU access blocked by the operating system`, and
   the reloaded stock module logged `NVRM: failed to initialize procfs.` The
   `nvidia_rs` procfs tree is created only when `/proc/driver/nvidia` does not
   already exist, so NVML was never exercised against `nvidia_rs` itself. That
   test remains open.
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
# wait until fuser /dev/dri/card0 /dev/nvidia* prints nothing
sudo rmmod nvidia_uvm nvidia_drm nvidia_modeset nvidia
sudo insmod kernel-open/nvidia_rs.ko pci_target=0000:05:00.0 gsp_abi=580
sudo python3 -c 'import os; os.close(os.open("/dev/nvidia-rs-rmapi-gpu0", os.O_RDWR))'
sudo dmesg | tail -40
```
