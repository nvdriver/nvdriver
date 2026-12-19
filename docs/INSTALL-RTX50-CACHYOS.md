# Installing nvdriver on GeForce RTX 50 compute cards (CachyOS)

A step-by-step path for one specific kind of machine: RTX 50 cards (GB20x) used for compute only, with the
console and desktop on another GPU. It was written on, and checked against, this host:

- CachyOS, kernel `7.3.9-2-cachyos` (clang, ThinLTO, IBT, no `CONFIG_MODVERSIONS`), Secure Boot off
- RTX 5070 Ti (GB203, `10de:2c05`) and RTX 5060 Ti (GB206, `10de:2d04`), no monitor on either
- stock `nvidia-open-dkms` and `nvidia-utils` 620.85.02, which stay installed

[INSTALL.md](INSTALL.md) remains the general guide. This page adds what it leaves out for these cards, and
`tools/install-wizard/` automates each step.

## Read this first

- **Status, not a promise.** [50-series-notes.md](50-series-notes.md) is the record. On `master`, the 5060 Ti
  has bare-metal reports with 620.85.02 userspace (GSP-RM boot, CUDA smoke, PyTorch, llama.cpp). The 5070 Ti
  has GSP-RM boot, `nvidia-smi` and a CUDA context on bare metal; its CUDA smoke was only reported from a VFIO
  guest. Vulkan, display output and PCIe P2P are not established for either card and are outside this guide.
- **Order.** Try the 5060 Ti alone first, then both cards. The wizard proposes that order.
- **The trial is reversible by rebooting.** In trial mode nothing is blacklisted, so the next boot loads the stock
  driver again. Making nvidia_rs permanent is a separate, later step.
- **A kernel driver can hang the machine.** Keep a second SSH session open as root for the whole trial, and be
  able to reach the machine physically. If a command times out, stop: do not retry it.
- **Never run `make` or `./install.sh` with `sudo`.** `install.sh` calls `sudo` itself. A build run as root
  leaves root-owned files in the checkout and the next build fails with `Permission denied`.
- The wizard never reboots the machine and never kills a process. It asks before every command that changes
  the system, and `--dry-run` prints those commands instead of running them.

## The short version

Run everything from the repository root, as your own user. Node 23.6 or later runs the TypeScript directly;
there is nothing to install or build.

```sh
node tools/install-wizard/wizard.ts doctor      # read-only: what is ready, what is not
node tools/install-wizard/wizard.ts firmware    # NVIDIA 580.178.04 GSP-RM image and GB20x boot files
node tools/install-wizard/wizard.ts build       # make modules, nothing installed or loaded
node tools/install-wizard/wizard.ts trial       # hand a card to nvidia_rs until the next reboot
node tools/install-wizard/wizard.ts verify      # first open, GSP-RM boot result, nvidia-smi, CUDA smoke
node tools/install-wizard/wizard.ts rollback    # uninstall and return to the stock driver
```

`node tools/install-wizard/wizard.ts` (or `./tools/install-wizard/wizard.ts`) without a step shows where you are
and offers the next step. Add `--dry-run` to any step to see what it would do. Every run writes a log under
`target/rtx50-wizard/logs/`, line by line, so it survives a hang.

## Step 1: doctor

```sh
node tools/install-wizard/wizard.ts doctor
```

Changes nothing. It reports:

- the build environment: `tools/install_preflight.py`, the pinned Rust toolchain, Secure Boot, root-owned files
  in the checkout;
- the NVIDIA cards, their current driver, and whether a display is attached (the wizard refuses cards with one);
- the three firmware files, compared byte for byte with NVIDIA's once step 2 has staged a reference;
- the installed NVIDIA userspace, and `nvidia-utils` files that no longer match their package
  (`pacman -Qkk nvidia-utils`);
- programs that hold `/dev/nvidia*`, and kernel health (taint bits, driver tasks stuck in uninterruptible sleep).

Fix every `FAIL` line before going on. Two that this host had:

- *root-owned files in the checkout*: `sudo chown -R "$(id -un):$(id -gn)" .` (the build step offers it).
- *a boot file that is not NVIDIA's*: step 2 sets it aside and installs the right one.

A `WARN` about a modified `libcuda` is yours to judge. A CUDA failure under a hand-patched library cannot be
attributed to the driver; `sudo pacman -S nvidia-utils` restores the packaged files.

## Step 2: firmware

```sh
node tools/install-wizard/wizard.ts firmware            # add --stage-only to stop before any sudo
```

With the default `ga10x_gsp=1`, nvidia_rs boots these cards on GSP-RM **580.178.04** whatever the installed
stock driver is, and requests three files:

- `nvidia/580.178.04/gsp_ga10x.bin`
- `nvidia/gb202/gsp/bootloader-580.bin`
- `nvidia/gb202/gsp/fmc-580.bin`

`install.sh` does not fetch them for GB20x (its automatic staging covers pre-GSP and Ada cards), and a host
with a 620 stock driver only has `nvidia/620.85.02/`. The step:

1. downloads `NVIDIA-Linux-x86_64-580.178.04.run` from download.nvidia.com (about 400 MB) and checks it
   against `RUN_SHA256` in `tools/ada_single_gpu_trial.sh`, the one place the repository pins it;
2. unpacks it under `target/rtx50-wizard/nvidia-580.178.04/pkg` (`--extract-only`: nothing is installed);
3. extracts the two GB20x boot files from the package's open-kernel object with
   `tools/extract_gsp_boot_ucode.py --chip gb202`;
4. compares each of the three files with what is installed and shows the `sudo install` commands for what is
   missing or different. A different copy is kept beside the new one as `<name>.~1~`; nothing is deleted.

Changes: files under `/lib/firmware/nvidia/580.178.04/` and `/lib/firmware/nvidia/gb202/gsp/`. Undo: remove
them (and rename a `.~1~` copy back if you want it).

By hand:

```sh
W=target/rtx50-wizard/nvidia-580.178.04 && mkdir -p "$W"
curl -fL --proto '=https' -o "$W/nv.run" \
  https://download.nvidia.com/XFree86/Linux-x86_64/580.178.04/NVIDIA-Linux-x86_64-580.178.04.run
grep '^RUN_SHA256=' tools/ada_single_gpu_trial.sh && sha256sum "$W/nv.run"     # the two must agree
sh "$W/nv.run" --extract-only --target "$W/pkg"
python3 -I tools/extract_gsp_boot_ucode.py --chip gb202 --out-dir "$W/fw" \
  --rm-object "$W/pkg/kernel-open/nvidia/nv-kernel.o_binary"
sudo install -D -m 0644 "$W/pkg/firmware/gsp_ga10x.bin" /lib/firmware/nvidia/580.178.04/gsp_ga10x.bin
for f in bootloader-580.bin fmc-580.bin; do
  sudo install -D --backup=numbered -m 0644 "$W/fw/gb202/gsp/$f" "/lib/firmware/nvidia/gb202/gsp/$f"
done
```

## Step 3: build

```sh
node tools/install-wizard/wizard.ts build
```

Runs `make modules` and checks that `kernel-open/nvidia_rs.ko` was built for the running kernel. The build
ends with `tools/check_kernel_module.py`, the static gate on the kernel object. Nothing is installed or loaded.
`utils.mk` detects the clang-built kernel and IBT on its own; no `LLVM=1` is needed here.

Optional: `sh tools/validate_all.sh --offline` runs the full offline gate. Keep `--offline`: without it the
last step loads the module on the host. Its QEMU guest steps need `qemu-system-x86_64`, `busybox` and `cpio`.

## Step 4: trial

```sh
node tools/install-wizard/wizard.ts trial
```

The step checks the prerequisites and kernel health, lets you choose the card(s), stops
`nvidia-persistenced`, waits until no process holds the GPUs (`sudo fuser`, all users), shows the exact
command, and runs it once you type `trial`:

```sh
AUTOLOAD=0 BUILD_BRIDGES=0 LOAD_DESKTOP_KMS=0 AUTO_TUNE=0 EXTRACT_FIRMWARE=0 \
  MODPROBE_ARGS='runtime_engines=1 pci_target=0000:03:00.0' ./install.sh
```

Why these settings:

- `AUTOLOAD=0`: trial mode. No blacklist, no autoload; a reboot returns the cards to the stock driver.
- `pci_target=<address>[,<address>]`: the card(s) nvidia_rs binds. Without it, it takes every NVIDIA GPU.
- `BUILD_BRIDGES=0`: the bridges exist to load stock `nvidia-uvm.ko`/`nvidia-modeset.ko` against nvidia_rs,
  which this setup does not use (nvidia_rs has its own UVM), and their build has failed on kernels without
  `CONFIG_MODVERSIONS` such as CachyOS.
- `LOAD_DESKTOP_KMS=0`: no display on these cards, so `nvidia_rs_modeset`/`nvidia_rs_drm` are not loaded.
- `AUTO_TUNE=0`: leaves the clock calibrator (`nvdriver-tune`) out; it only calibrates Volta (GV100) cards.
- `EXTRACT_FIRMWARE=0`: step 2 already staged the firmware; the installer's own extraction targets other families.

What `install.sh` does with them, in order: rebuild; unload the stock `nvidia*` modules **for all NVIDIA
cards**; copy the modules to `/lib/modules/$(uname -r)/updates/nvdriver`; write `/etc/modprobe.d/nvdriver.conf`
(options only), `/etc/udev/rules.d/70-nvdriver.rules`, `/etc/default/nvdriver-tune`, and
`nvdriver-devnodes.service` (installed, not enabled); load `nvidia_rs`; bind-mount its nodes onto
`/dev/nvidiactl`, `/dev/nvidia0` and `/dev/nvidia-uvm` so unmodified `nvidia-smi` and CUDA find them.

Things to know:

- While one card is on trial, the other has no driver: the stock module cannot stay loaded next to
  nvidia_rs in this mode.
- Stop your own GPU programs yourself (on this host: the llama-webui NVML worker). If something still holds
  the stock driver, its modules stay loaded and the takeover is incomplete; the step detects that and tells
  you to roll back.
- The wizard stops `nvidia-persistenced` before `install.sh` runs. Otherwise the installer would restart it
  at the end, and that restart would be the first open of the GPU, outside any timeout.
- For the second round, run `trial` again and choose all cards. `install.sh` reloads nvidia_rs with both
  addresses.

## Step 5: verify

```sh
node tools/install-wizard/wizard.ts verify
```

Each command that opens a GPU node runs under its own `timeout`, and kernel health is checked between them:

1. first open of each `/dev/nvidia-rs-rmapi-gpuN` (45 s limit). This is what boots GSP-RM on the card;
2. the kernel log must show `ga10x: GSP-RM up: ... result <ms> 0` for each card (second number 0);
3. `/sys/module/nvidia/initstate` reads `live` (nvidia_rs presents that name, NVML checks it);
4. `nvidia-smi -L` and a `--query-gpu` line (60 s each);
5. on request, `tools/vm/ga10x_cuda_smoke.py` per card (vector add, pinned copies, UVM, graphs, VMM, two
   processes; 300 s each);
6. the driver's own temperature reading from `/sys/class/hwmon`.

A card that passes is recorded in `target/rtx50-wizard/state.json`. That record is what `persist` requires.

**If anything times out, stop.** Do not rerun the command. Look at `sudo dmesg | tail -50`. If a task is stuck
in the driver, a reboot is the way out, and a normal `reboot` can hang on such a task:

```sh
sudo sh tools/emergency_reboot.sh --capture    # saves task stacks under reports/
sudo sh tools/emergency_reboot.sh --confirm    # sync, remount read-only, restart through sysrq
```

The stock driver is back on that boot.

By hand:

```sh
timeout -k 5 45 sh -c 'exec 3<>/dev/nvidia-rs-rmapi-gpu0'; echo "exit $?"
sudo dmesg | grep 'GSP-RM up'
timeout 60 nvidia-smi -L
CUDA_VISIBLE_DEVICES=0 timeout 300 python3 tools/vm/ga10x_cuda_smoke.py
```

## Step 6: rollback

```sh
node tools/install-wizard/wizard.ts rollback
```

Checks kernel health, waits until the GPUs are free, runs `./uninstall.sh` (unloads nvidia_rs, removes its
modules and the configuration `install.sh` wrote; the firmware from step 2 stays), then offers two ways back:

- **reboot when it suits you** (recommended): the stock driver initializes the cards from a cold state;
- **load the stock driver now** (`sudo modprobe nvidia`, then `nvidia-smi -L` under a timeout). The 50-series
  notes record this working on both models, but a reboot is the cleaner path.

A plain reboot during a trial also brings the stock driver back; run `rollback` afterwards to remove the
leftover files.

## Step 7, later: persist

```sh
node tools/install-wizard/wizard.ts persist
```

Only after `verify` passed for every card on the running kernel. It runs the same `install.sh` command with
`AUTOLOAD=1` and both addresses, which additionally blacklists the stock modules
(`/etc/modprobe.d/nvdriver.conf`), autoloads nvidia_rs (`/etc/modules-load.d/nvdriver.conf`) and enables
`nvdriver-devnodes.service`; then it offers `sudo mkinitcpio -P` so the blacklist holds in early boot.

Consequences to accept first:

- **Kernel upgrades.** The modules are installed for one kernel release and are not rebuilt by pacman. After a
  kernel upgrade, boot the new kernel and run `persist` again. Until then the cards have no driver: stock is
  blacklisted.
- **Userspace upgrades.** `nvidia-utils` keeps upgrading with the system. `install.sh` warns when the
  installed version is outside the profiles it supports (580, 615, 620, 621).
- **Going back**: `rollback`, let it rebuild the initramfs, reboot.

## Troubleshooting

**`Permission denied` under `target/` during the build.** An earlier `sudo make` or `sudo ./install.sh` left
root-owned files. `sudo chown -R "$(id -un):$(id -gn)" .` from the repository root.

**`nvidia-smi`: `GPU access blocked by the operating system`.** `/sys/module/nvidia/initstate` is not `live`:
either stock `nvidia` was still loaded when nvidia_rs came up (roll back, free the GPUs, retry), or the bind
mounts are missing (`sudo bash tools/bind_dev_nodes.sh --bind`). See also the Troubleshooting section of
[INSTALL.md](INSTALL.md).

**`install.sh` prints `WARN: stock nvidia is still pinned`.** A process held the stock driver. The trial step
reports the takeover as incomplete. Roll back, find the process with `sudo fuser -v /dev/nvidia*`, stop it,
retry.

**No `GSP-RM up` line, or a non-zero result.** Check the three firmware files with `doctor` first: a
`bootloader-580.bin` or `fmc-580.bin` taken from another driver release has the right name and the wrong
content. Then collect `sudo dmesg | grep nvidia_rs` for a bug report and roll back.

**CUDA fails although `nvidia-smi` works.** Check `doctor` for a modified `libcuda`. To try NVIDIA's 580.178.04
userspace without installing it (taken from `tools/ada_single_gpu_trial.sh`, not exercised on this host):

```sh
P=target/rtx50-wizard/nvidia-580.178.04/pkg; L=target/rtx50-wizard/userspace-580; mkdir -p "$L"
for n in libcuda libnvidia-ml libnvidia-ptxjitcompiler libnvidia-nvvm libnvidia-gpucomp; do
  cp "$P/$n.so.580.178.04" "$L/"
done
ldconfig -n "$L"
LD_LIBRARY_PATH="$L" timeout 60 "$P/nvidia-smi" -L
LD_LIBRARY_PATH="$L" timeout 300 python3 tools/vm/ga10x_cuda_smoke.py
```

Do not alternate 620 and 580 clients on a loaded module: with the default `driver_version=auto` a later CUDA
process can fail with error 803 ([#1581](https://github.com/nvdriver/nvdriver/issues/1581)). Reload the module
(`trial` again) between the two.

## Where things are

- `tools/install-wizard/wizard.ts`: entry point; `steps/` one file per step; `lib/plan.ts` the pure logic,
  tested by `cd tools/install-wizard && node --test`.
- `target/rtx50-wizard/logs/`: one log per run. `target/rtx50-wizard/state.json`: the active trial and the
  verified cards. `target/rtx50-wizard/nvidia-580.178.04/`: the download and what was unpacked from it (about
  1.9 GB; safe to delete once the firmware is installed and you do not need the fallback userspace).
