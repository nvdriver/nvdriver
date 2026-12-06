# Nix and NixOS

The flake builds `nvidia_rs.ko` for whatever kernel a NixOS host runs. It plugs into NixOS's
own `hardware.nvidia` module, so moving a host from the stock NVIDIA kernel driver to nvdriver
(and back) is a one-line change.

## Switching a NixOS host to nvdriver

Add the input:

```nix
inputs.nvdriver = {
  url = "github:QuixiAI/nvdriver";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

Both module examples below take `inputs` as a module argument, which the flake input alone does
not provide: the host's `nixosSystem` call must pass it with `specialArgs = { inherit inputs; };`.
Then, in the host's configuration:

```nix
{ config, inputs, ... }: {
  # once; it does nothing until the package below is an nvdriver one
  imports = [ inputs.nvdriver.nixosModules.default ];

  # the stock NVIDIA setup, unchanged
  services.xserver.videoDrivers = [ "nvidia" ];
  hardware.nvidia.open = true; # false on Maxwell, Pascal and Volta

  # the switch: delete this line to go back to the stock driver
  hardware.nvidia.package = inputs.nvdriver.lib.nvidiaPackage config.boot.kernelPackages { };
}
```

`hardware.nvidia.open` is for the stock driver. Its open kernel modules support only Turing and
newer, so a Maxwell, Pascal or Volta host keeps `false`. nvdriver replaces both the open and the
closed modules, so the setting does not change what loads while nvdriver is the package.

The running stock `nvidia.ko` cannot be unloaded while a desktop or CUDA program uses it, so
apply the change with `nixos-rebuild boot` and reboot. The previous generation stays in the boot
menu as the way back.

### Trying it next to the stock driver

To try nvdriver without making it the default, put the switch in a
[specialisation](https://nixos.org/manual/nixos/stable/#sec-specialisation). The default boot
entry keeps the stock driver, and the bootloader gets an extra entry with nvdriver:

```nix
{ inputs, ... }: {
  imports = [ inputs.nvdriver.nixosModules.default ];

  services.xserver.videoDrivers = [ "nvidia" ];
  hardware.nvidia.open = true; # false on Maxwell, Pascal and Volta

  specialisation.nvdriver.configuration = { config, lib, ... }: {
    hardware.nvidia.package = lib.mkForce (inputs.nvdriver.lib.nvidiaPackage config.boot.kernelPackages { });
  };
}
```

`lib.mkForce` lets the entry replace a `hardware.nvidia.package` the host already sets for the
stock driver. `hardware.nvidia.open` stays outside the specialisation: the default entry runs the
stock driver, and NixOS requires the setting for drivers 560 and newer.

Run `nixos-rebuild boot` (or `nh os boot`), then pick the `nvdriver` entry when booting. nvdriver
cannot drive a display yet, so a desktop session cannot run on the GPU it owns. Test from SSH or a
text console with the commands under [Checking it after a reboot](#checking-it-after-a-reboot),
then reboot into the default entry. Give every command that opens `/dev/nvidia*` a `timeout`.

### What changes

`lib.nvidiaPackage kernelPackages { ... }` takes an NVIDIA driver package from nixpkgs and
swaps only its kernel modules (`open` and `mod`) for nvdriver's. They are built for the exact
kernel in `kernelPackages`. That can be a kernel from another flake (CachyOS, zen, ...); it does
not have to come from this flake's nixpkgs. The rest stays stock: `libcuda`, NVML,
`nvidia-smi`, GL/Vulkan/EGL, the GSP firmware, `nvidia-settings` and `nvidia-persistenced`. The
`hardware.nvidia` module installs all of it as usual.

The package installs every module `kernel-open/Kbuild` builds: `nvidia_rs.ko`, which takes the
place of `nvidia.ko` and `nvidia-uvm.ko` (UVM is built in), `nvidia_rs_modeset.ko`,
`nvidia_rs_drm.ko` (only on kernels with `CONFIG_DRM`) and `nvidia_rs_peermem.ko`. As with
`install.sh`, only `nvidia_rs` is loaded. A GPU owned by nvidia_rs serves CUDA, NVML and
NVENC/NVDEC, but cannot drive a desktop: `nvidia_rs_drm` registers a DRM device (GEM, PRIME,
syncobj, the `DRM_IOCTL_NVIDIA_*` ioctls) with no CRTCs or connectors yet. A monitor attached
to the GPU gets at most the firmware framebuffer. To load the other modules anyway, name them:
`boot.kernelModules = [ "nvidia_rs_drm" ];`, or `modprobe nvidia_rs_drm` for one boot.

`nixosModules.default` adds what nvidia_rs needs on top:

- `modprobe` aliases from the stock module names (`nvidia`, `nvidia_uvm`, `nvidia_modeset`,
  `nvidia_drm`) to `nvidia_rs`, so the stock module's module list loads nothing else (not
  `nvidia_rs_modeset` or `nvidia_rs_drm`, which `install.sh` does not load either). It also
  loads `nvidia_rs` explicitly, because it has no PCI aliases and never autoloads.
- The stock module names (`-` or `_` spelling, plus `nvidia_peermem`) removed from
  `boot.initrd.kernelModules` and `boot.initrd.availableKernelModules`, for example when an
  early-KMS setup lists them or a specialisation inherits them from the stock host config. The
  package has no `.ko` under those names, and the initrd's module closure is resolved without the
  aliases, so it would fail to build. `nvidia_rs` loads after the initrd. Other initrd modules are
  kept, and a configuration that does not use nvdriver's package is left alone.
- `options nvidia_rs ...`, from `hardware.nvdriver.moduleParams`, which starts with these
  defaults:

  | parameter | default | |
  |---|---|---|
  | `pci_target` | `"*"` | every NVIDIA display-class device; a BDF list (`"0000:01:00.0,..."`) leaves the others alone |
  | `runtime_engines` | `1` | boot the engines at first open and keep them live |
  | `gsp_abi` | from the userspace | `580` for 580.178.04, `620` for 620.70.06 / 620.73.04 |
  | `ga10x_gsp` | from the userspace | `1` for 580.178.04, `0` for 620: the `ga10x*.rs` path boots GSP-RM 580.178.04 only |
  | `driver_version` | from the userspace | the version string libcuda and NVML check |

  Override any of them, or add others (see the README's module options):
  `hardware.nvdriver.moduleParams.pci_target = "0000:01:00.0";`. The stock
  `hardware.nvidia.moduleParams` cannot carry them: it accepts only NVIDIA's own module names.
  Also, modprobe applies `options nvidia ...` only when the module is loaded under the name
  `nvidia`.
- Bind mounts from `/dev/nvidia-rs-rmapi-ctl`, `/dev/nvidia-rs-rmapi-gpuN` and
  `/dev/nvidia-rs-uvm` onto `/dev/nvidiactl`, `/dev/nvidiaN` and `/dev/nvidia-uvm`, the paths
  unmodified userspace opens (the same as `tools/bind_dev_nodes.sh`). A udev rule starts
  `nvdriver-bind@<node>.service` as each node appears.
- The `/dev/char` links `install.sh`'s udev rule publishes: `195:255`, `195:N`, `195:254` and
  `504:0`, pointing at the control, GPU, modeset and UVM nodes. NVML looks the nodes up through
  them, and without them `nvidia-smi` reports *GPU access blocked by the operating system*
  (#178).
- The firmware packs `install.sh` extracts for GV100, Maxwell and Pascal
  (`nvidia-rs/580.178.04/{gv100,gm20x,gp100,gp10x}.fw`), added to `hardware.firmware` next to the
  stock GSP firmware. `tools/extract_gv100_firmware.py` copies them unchanged out of the 580.178.04
  installer's `nv-kernel.o_binary`, whatever the userspace, so a 620 userspace also downloads that
  installer.
- With `hardware.nvidia-container-toolkit.enable`, each bind also restarts
  `nvidia-container-toolkit-cdi-generator.service`. The toolkit does that on the `nvidia`
  module's udev event, which `nvidia_rs` never sends. NVML in a container resolves the nodes
  through `/dev/char` too, and a container's own `/dev` has none (#159). The host's links are
  relative to the raw `nvidia-rs-*` nodes, which the CDI spec does not inject, so they would
  dangle in a container. Each bind therefore also writes an absolute link to the stock path
  (`195:255 -> /dev/nvidiactl`, `195:N -> /dev/nvidiaN`, `504:0 -> /dev/nvidia-uvm`) into
  `/run/nvdriver/char`, and the module adds that directory to
  `hardware.nvidia-container-toolkit.mounts` as the container's `/dev/char` (read-only,
  `nosuid`, `rbind`). `install.sh` instead patches the host's `/dev/char` into the spec that
  `nvidia-cdi-refresh.service` writes.

#### No `/sys/module/nvidia`

The module does not stage `/sys/module/nvidia/initstate` or `/sys/module/nvidia_uvm/initstate`.
The kernel creates those only for modules with those exact names. `tools/rmapi_namespace_launcher.py`
stages them in a private mount namespace for each process it starts. The check on them that makes
NVML fail with *GPU access blocked by the operating system* (#133) is in the setuid
`/usr/bin/nvidia-modprobe`, which libnvidia-ml runs. Its result depends on the helper version
(#410). NixOS does not install that helper. It runs `nvidia-modprobe` from its own udev rules, and
only on the stock modules' events. Without the helper, the libraries do not require the files:
with `/sys/module` hidden in a private mount namespace on a NixOS host, `nvidia-smi -L` (NVML
620.73.04) and `cuInit` / `cuDeviceGetCount` (libcuda 620.73.04) succeeded as an unprivileged
user. NVML 580.178.04 failed with *Driver/library version mismatch* whether the files were
visible or not, so it got as far as the version check. That host ran the stock 620.73.04 module,
not nvidia_rs. Covering `/sys/module` for the whole host would hide every module loaded
after the cover from kmod (#62).

### Options

```nix
inputs.nvdriver.lib.nvidiaPackage config.boot.kernelPackages {
  userspace = "580.178.04";  # default
}
```

`userspace` is the NVIDIA driver nvidia_rs is paired with. nvidia_rs implements three releases:
580.178.04, 620.70.06 and 620.73.04. Evaluation fails with a message for anything else. It
accepts:

- `"580.178.04"`, the release nvdriver was reverse-engineered against. nixpkgs does not carry
  it, so the flake builds it with `nvidiaPackages.mkDriver` (`nix/nvidia-580.nix`). Nothing
  caches that build, so the first build downloads NVIDIA's installer.
- the name of a `kernelPackages.nvidiaPackages` attribute (`"stable"`, `"production"`, ...).
  `"stable"` is 620.73.04 on current nixos-unstable.
- a driver package for the same kernel.

Which release a GPU needs:

| GPU | `userspace` |
|---|---|
| Turing through Blackwell (GSP-RM) | `"580.178.04"`: nvidia_rs's default path (`ga10x_gsp=1`) boots GSP-RM 580.178.04. A 620 userspace (`"stable"`) sets `ga10x_gsp=0` and uses the `gsp_abi=620` path instead |
| Maxwell, Pascal, Volta (no GSP) | any of the three |

Turing does not start yet. On the one Turing card tried through the flake (RTX 2070 SUPER,
TU104), nvidia_rs stops before the GPU's firmware runs: it refuses the card's FWSEC descriptor
(`ga10x: VBIOS: FWSEC descriptor refused`). That happens before any file is loaded, so the
userspace version does not matter, and `install.sh` hits it too. Two known gaps (#236) would stop
that card next:

- nvidia_rs needs a BAR1 of at least 512 MiB. The 2070 SUPER's BAR1 is 256 MiB, and cannot be
  resized larger.
- Turing also loads `nvidia/tu102/gsp/booter_load-580.bin` and `booter_unload-580.bin`. Neither
  `install.sh` nor the flake installs them.

Volta with CUDA 13 also needs [`volta-forever`](https://github.com/nbald/volta-forever).
`install.sh` installs it; the flake does not package it.

### Checking it after a reboot

```sh
lsmod | grep nvidia_rs
journalctl -k -b | grep -iE 'nvidia_rs|gsp'
findmnt -l -o TARGET,SOURCE | grep -F /dev/nvidia      # bind mounts onto the stock paths
ls -l /dev/char/195:* /dev/char/504:0                   # the links NVML resolves the nodes through
systemctl status 'nvdriver-bind@*'
timeout 30 nvidia-smi
NIXPKGS_ALLOW_UNFREE=1 nix shell --impure nixpkgs#cudaPackages.saxpy -c timeout 60 saxpy   # a CUDA kernel
```

## Flake outputs

| output | |
|---|---|
| `lib.nvidiaPackage` | the function above |
| `nixosModules.default` (`nvdriver`) | the wiring above |
| `packages.x86_64-linux.nvdriver-modules` (`default`) | the kernel modules for this flake's nixpkgs `linuxPackages`; a build check, not what a host loads |
| `packages.x86_64-linux.nvdriver-modules-latest` | the same for `linuxPackages_latest` |
| `checks.x86_64-linux.*` | both module builds, and `nixos-module`: a NixOS VM test (no GPU) that `nvidia_rs` loads through the stock names with its parameters, that the nodes are bound onto `/dev/nvidia*`, and that the GSP firmware and the pre-GSP firmware packs are installed. Without KVM it runs under TCG and takes a few minutes. |
| `devShells.x86_64-linux.default` | the pinned toolchain from `rust-toolchain.toml`, Python, kmod, pahole |

The kernel build reads the toolchain pin from `rust-toolchain.toml` (through
[rust-overlay](https://github.com/oxalica/rust-overlay)), adds the kernel arch's bare-metal
`core`, and runs the same `make modules` as everywhere else, including
`tools/check_kernel_module.py`. The Rust object is partially linked with GNU `ld`, as upstream
does, even on clang-built kernels. The modules land in `lib/modules/<version>/extra/nvdriver`.
The UVM and modeset bridges, which exist for stock companion modules, are not built.

Only `x86_64-linux` is wired up. `ARCH=arm64` builds upstream but has not been tried through Nix.

## Developing with Nix

```sh
nix develop              # toolchain, python3, kmod, pahole
nix build .#nvdriver-modules
nix flake check
```

There is no `/lib/modules/$(uname -r)/build` on NixOS. In the dev shell, point the Makefile at
the `dev` output of a gcc-built kernel, such as the one the flake's checks use:

```sh
kdev=$(nix build --no-link --print-out-paths .#nvdriver-modules.passthru.kernel.dev)
make modules KERNEL_OUTPUT=$kdev/lib/modules/$(ls $kdev/lib/modules)/build
```

The dev shell has no clang, so for a clang-built kernel (CachyOS and the like) build through
`lib.nvidiaPackage` instead. It uses the kernel's own toolchain.
