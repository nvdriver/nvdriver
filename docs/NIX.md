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

If the host already sets `hardware.nvidia.package` for the stock driver, replace that line with
this one, and put it back to switch back. A second definition fails the build; `lib.mkForce`, as
in the specialisation below, overrides it instead.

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
`hardware.nvidia` module installs all of it as usual. nvidia_rs has no
`NVreg_PreserveVideoMemoryAllocations` (its `/proc/driver/nvidia/params` shows 0) and no
`/proc/driver/nvidia/suspend`. With `hardware.nvidia.powerManagement.enable`, the stock
`nvidia-suspend`, `nvidia-hibernate` and `nvidia-resume` units, which it installs while
`kernelSuspendNotifier` is off, do nothing (`nvidia-sleep.sh` exits when that file is missing).
With the notifier on or off, no video memory is saved the way the stock driver saves it.
Evaluation warns about it.

The package installs every module `kernel-open/Kbuild` builds: `nvidia_rs.ko`, which takes the
place of `nvidia.ko` and `nvidia-uvm.ko` (UVM is built in), `nvidia_rs_modeset.ko`,
`nvidia_rs_drm.ko` (only on kernels with `CONFIG_DRM`) and `nvidia_rs_peermem.ko`. Only
`nvidia_rs` is loaded. A GPU owned by nvidia_rs serves CUDA, NVML and NVENC/NVDEC. Display output
through `nvidia_rs_modeset` and `nvidia_rs_drm` is still being brought up; the README's support
matrix has its state for each GPU. `install.sh` loads both on a host with an NVIDIA display
controller (its `LOAD_DESKTOP_KMS` default, with `nvidia_rs_drm modeset=1`). The flake leaves
that to the host. To load them, name them:
`boot.kernelModules = [ "nvidia_rs_modeset" "nvidia_rs_drm" ];`, with
`boot.extraModprobeConfig = "options nvidia_rs_drm modeset=1";` for KMS, or `modprobe` them for
one boot.

`nixosModules.default` adds what nvidia_rs needs on top:

- `modprobe` aliases from the stock module names (`nvidia`, `nvidia_uvm`, `nvidia_modeset`,
  `nvidia_drm`) to `nvidia_rs`, so the stock module's module list loads nothing else (not
  `nvidia_rs_modeset` or `nvidia_rs_drm`; see above). It also loads `nvidia_rs` explicitly,
  because it has no PCI aliases and never autoloads.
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
  | `runtime_engines` | `1` | boot the engines at first open and keep them live. With no stock module loaded, nvidia_rs then also holds the stock device numbers (major 195) and presents `/sys/module/nvidia` |
  | `uvm_sysfs_compat` | `1` | present `/sys/module/nvidia_uvm` too (below), as `install.sh` does for a standalone install |
  | `gsp_abi` | from the userspace | `580` for 580.178.04, `620` for 620.70.06 / 620.73.04 |
  | `ga10x_gsp` | from the userspace | `1` for 580.178.04, `0` for 620: the `ga10x*.rs` path boots GSP-RM 580.178.04 only |
  | `driver_version` | from the userspace | the version string libcuda and NVML check |

  Override any of them, or add others (see the README's module options):
  `hardware.nvdriver.moduleParams.pci_target = "0000:01:00.0";`. The stock
  `hardware.nvidia.moduleParams` cannot carry them: it accepts only NVIDIA's own module names.
  Also, modprobe applies `options nvidia ...` only when the module is loaded under the name
  `nvidia`.
- The paths unmodified userspace opens, from `tools/bind_dev_nodes.sh`, which `install.sh`'s
  `nvdriver-devnodes.service` runs too. A udev rule starts an instance of
  `nvdriver-bind@.service` for each nvidia_rs node as it appears, named after the node's sysfs
  path (`systemctl status 'nvdriver-bind@*'` lists them). Since the instances own the stock paths,
  `tools/dev_reload.sh` refuses to run under a running systemd where `nvdriver-bind@.service` is
  installed, or where `systemctl` cannot tell, before it changes anything. So do
  `tools/ioctl_capture/capture_stock.sh swap` and `restore`: a stock capture round trip is not
  supported there. Both scripts ask `tools/bind_units_gate.sh`; `restore` asks before it unloads the
  stock modules, and the `dev_reload.sh` it runs takes that answer from it alone. To load a new build
  there, do by hand what `dev_reload.sh` does. First run `sh tools/dev_health.sh pre`, which opens
  no GPU node, and check that the new build is for the running kernel: the first word of
  `modinfo -F vermagic kernel-open/nvidia_rs.ko` is `uname -r` (the dev shell's build below is for
  the flake's kernel). Change nothing unless both pass; a kernel oops or a stuck NVIDIA task, which
  the health check reports, needs a reboot. Run each `rmmod` and each GPU unbind below in the
  background and wait for it with a deadline, as `dev_reload.sh` does:

  ```sh
  <command> & pid=$!
  for _ in $(seq 60); do kill -0 $pid 2>/dev/null || break; sleep 1; done
  if kill -0 $pid 2>/dev/null; then echo "still running"; else wait $pid; echo "status $?"; fi
  ```

  If it is still running after those 60 seconds, leave it (it cannot be killed) and stop there,
  as you do when its status is not 0: go on to no later step, and load no new build. Each of the
  first three steps removes something that keeps `rmmod nvidia_rs` from unloading it:

  1. Stop `nvidia-persistenced` if it runs, and close anything else that holds a `/dev/nvidia*`
     node open.
  2. Note which of `nvidia_rs_drm`, `nvidia_rs_modeset` and `nvidia_rs_peermem` are loaded and
     their parameters (`/sys/module/<name>/parameters`, gone once a module is unloaded), then unload
     them in that order, each with the wait above (`rmmod <name>`). Stop if one is still loaded.
  3. Unbind each GPU from nvidia_rs, which tears it down as a removal does, one at a time and with
     the wait above (`echo <bdf> > /sys/bus/pci/drivers/nvidia_rs/unbind`), for each `<bdf>` in
     that directory. A GPU that has enabled DMA holds the module until then. Stop too if the GPU
     is still listed there.
  4. `rmmod nvidia_rs` with the wait above, and stop if `/sys/module/nvidia_rs` is still there.
     Then `insmod` the new build. `insmod` reads no `modprobe.d`, so give it the
     parameters the module sets, which `modprobe -c | grep '^options nvidia_rs'` lists. If
     `insmod` fails, stop here. The instances unbind the aliases as the nodes go and bind them
     when they come back.
  5. `insmod` the new build's modules from step 2, in the reverse order and with the same
     parameters. If step 1 stopped `nvidia-persistenced`, start it again only once
     `/sys/module/nvidia_rs/initstate` reads `live`, `systemctl list-units 'nvdriver-bind@*'`
     lists an active instance for each of `/dev/nvidia-rs-rmapi-ctl`, `/dev/nvidia-rs-uvm` and
     `/dev/nvidia-rs-rmapi-gpu*` (an empty list is not enough), and `sh tools/dev_health.sh pre`
     passes again. Otherwise leave the daemon stopped: its start opens the GPU nodes.

  `modprobe nvidia_rs` loads the installed module, the flake's build, with those options, not a
  build from the tree. Elsewhere the scripts work as their headers describe.
  Each instance runs the script for its own node only (`--only nvidiactl`, `nvidia-uvm` or
  `nvidiaN`):

  - `/dev/nvidiactl` and `/dev/nvidiaN` are character nodes with the stock numbers (195:255 and
    195:N), which nvidia_rs registers when no stock module holds them; libnvidia-ml checks the
    major. Where nvidia_rs does not hold them (`runtime_engines=0`), they are bind mounts of
    `/dev/nvidia-rs-rmapi-ctl` and `/dev/nvidia-rs-rmapi-gpuN`.
  - `/dev/nvidia-uvm` is a bind mount of `/dev/nvidia-rs-uvm`.
  - The control and UVM instances also create `/dev/nvidia-caps/nvidia-cap{1,2,4323}`, with the
    stock driver's modes (400, 444, 400).

  One `--bind` or `--unbind` of the script runs at a time, whoever starts it: the script takes
  `/run/nvdriver/bind_dev_nodes.lock` first. A `--bind` waits for it at most 60 seconds and an
  `--unbind` as long as it takes, so a stop does not skip its teardown because another run is slow,
  or either waits as many seconds as `NV_RS_BIND_LOCK_WAIT` says (the units do not set it). An
  instance's stop still has at most 5 minutes (`TimeoutStopSec`), as its start does, so that a
  holder that never lets go cannot hold up shutdown: an unbind cut off while it waits for the lock
  leaves the stock path, its bind and the `/run/nvdriver/char` link as they are, as a failed unbind
  does (below). One cut off later may have taken off some of the binds: check the path
  (`findmnt /dev/<alias>`) and the link, and run `--unbind --only <alias>` by hand to finish. A run
  that cannot have the lock exits with status 75 without changing anything, and one whose `flock`
  fails otherwise exits 1, also before any change. `--list-bound` and `--live --only <alias>...`
  (exit 0 when each alias is live, as below, and its stock path is no symlink, which the CDI
  generator skips) only read, and take no lock. Each instance also
  holds `/run/nvdriver/lock` around its run, for the capability nodes the control and UVM instances
  share (below); the script's lock is another file, taken inside that one.

  nvidia_rs publishes a node before it takes major 195 and, with `compat_chardev_major=1`, before
  the kernel makes the stock-named node, so an instance first waits until nvidia_rs has finished
  loading and, for a stock-named node, until udev has set it up (at most 10 seconds). A stock-named
  device that is there but that udev has not set up by then fails the start, which leaves the path as
  it is: the kernel's node keeps the kernel's mode until udev replaces it. A bind
  replaces only an earlier bind of the same node: a mount of someone else's on the stock path stays,
  and the instance fails before it takes off any bind of the node, over that mount or under it. A
  mount already there that opens the node's device number is kept. When it is a bind of an earlier
  node of that name, gone since (`rmmod nvidia_rs` without an unbind, or a stop whose unbind did not
  run), the path shows that node's deleted inode, with its old mode and owner, and the kernel mounts
  nothing over a deleted file: the bind stays and takes the live node's mode and owner, the mode
  narrowed first as for a major-195 node (below). Any other such mount is kept as it is. The script
  reads the mounts from `/proc/self/mountinfo`. A bind of the node is a mount of the filesystem
  `/dev` is on, rooted at the node's path in it (with `//deleted` once the node has gone), so a
  mount of another file with the node's name is not one. Which of several mounts on a path is
  visible comes from their parent IDs, not from the order mountinfo lists them in: a mount that
  propagates to a path where something is already mounted goes under it but is listed after it.
  Mounts on a path that do not form one stack on `/dev`'s mount are left alone: the unbind fails,
  and so does a bind, unless the path opens the node's device number. Where `/dev` is shared, as
  systemd makes it, a bind of the node joins `/dev`'s peer group, so a mount made over the bind on
  the stock path is also mounted over the node itself. The node's path then shows the other file, so
  a bind fails while anything but the node is mounted on it.

  Each instance is bound to its node (`BindsTo=`). When the node goes away (`rmmod nvidia_rs`),
  when the unit is stopped, or after a start that failed part way, `ExecStopPost=` runs the
  script's `--unbind` for that node: it removes the node's bind mounts on the stock path, an older
  one under the visible one included, and the stub file. It does so only when the start it follows
  claimed the path: that start's run of the script creates
  `/run/nvdriver/claim/<major:minor>.<invocation>` (`NV_RS_BIND_CLAIM`, named after systemd's
  `$INVOCATION_ID` for the start) just before it keeps the stock path as it is or first changes it:
  after the lock, the checks of the node and of the mounts on the path, and any new node it is to
  put there. The unbind removes the claim whatever its result. When it succeeds, the
  `/run/nvdriver/char` link (below) goes too, or is put back while the stock path is still live;
  when it fails, the link stays as it is. Without a claim of its own start, as after a start that
  could not have the lock (status 75; the unit stays failed until it is started again), was stopped
  before it had it, or failed one of those steps, the instance has kept and changed nothing since
  that start, and its `ExecStopPost=` unbinds nothing: the stock path stays as a run by hand or
  another caller left it, a bind put right by hand after an unbind that failed included. A claim an
  earlier start left does not count. The instance's own bind from before that failed unbind stays
  too, since the two cannot be told apart: a later start that has the lock
  takes it over and its stop removes it, or the script's `--unbind --only <alias>`, run by hand,
  does. A mount on the stock path that is not a bind of the node, for example one that was there
  when a start failed, is left alone; if it covers a bind of the node, the unbind fails, since that
  bind cannot be removed while the mount is there. It removes only mounts it has identified, so it
  also fails when it cannot read mountinfo. A claimed stop takes off every bind of the nvidia_rs
  node's name on the stock path, whoever made it: a bind made by hand for a new node of that name,
  while the stop of the instance for the old one waits for the lock, goes too. Bind by hand once
  that stop has run, or again after it.
  A bind that a program still holds open once its node is gone (a GPU that went away, whether or
  not a new node of that name has come since) is detached lazily: the program keeps its file, and
  the stock path no longer leads to a number another device can be given; a busy bind of the node
  that is there fails the unbind. `umount` takes off whatever is visible at a path, and Linux has no
  unmount by mount ID. So each unmount follows a read of the mounts that names the one it takes
  off, and the lazy one, after a failed unmount, reads them again and goes ahead only if the
  visible mount is still that one (by its mount ID); otherwise it fails. A privileged
  program that changes the mounts on the path between that read and the unmount can still have
  its mount taken off. The control and UVM instances share the capability nodes, and the last of
  them to unbind removes them, whether the units stop because of `rmmod` or are stopped by hand:
  the script's `--unbind --only` keeps them while the one of the control and UVM aliases it did not
  select is still live, or the selected control alias is a major-195 node that the unbind leaves
  open (below), whoever runs it: a live alias's stock path opens the device of its nvidia_rs node, which is there (a bind of the node, made by hand or not, or of an earlier
  node with its device number, or for the control and GPU aliases a major-195 node while nvidia_rs
  has major 195). Another device at the path does not count, and neither does a node that is a
  symlink, or a visible bind of an earlier node that had another number. A mount
  over both the node and its stock path counts only with a bind of the node under it on the stock
  path. With
  `NV_RS_UNBIND_DROP_CAPS=1`, which `tools/dev_reload.sh` sets for its unbind before it unloads the
  driver, an unbind removes them whatever it selects and whatever is still live, as every
  `--unbind` did before these rules. While stock `nvidia.ko` is loaded, the nodes are its own: no
  unbind removes them, with `NV_RS_UNBIND_DROP_CAPS=1` too, and the unbind still succeeds. An instance's unbind leaves a major-195 node the script made
  with no access (`NV_RS_UNBIND_CLOSE_NODES=1`: mode `0`, and its record, below, says so) until the
  next bind gives it its node's
  mode and owner again (udev's, with `compat_chardev_major=1`, below), so a GPU that takes the
  same minor later is not opened with the settings of the one before it, and such a node is not
  live while it keeps mode `0` (udev can give it a mode again on its own): the last of the control
  and UVM instances to unbind removes the capability nodes whichever of the two stops first. The
  unbind removes the node instead, and the next bind makes it again, where nvidia_rs has registered
  a device for its number (`compat_chardev_major=1`), since any udev event for that device, queued
  or replayed, would give the node a mode again, and where it cannot close the node or write its
  record. A node
  under a mount that someone else left on the stock path is not closed: the unbind leaves the
  mount, and the node keeps its mode under it, to show again once the mount goes. Check the path
  before another GPU takes that minor. The other exception is a `/dev/nvidiactl` the kernel made
  (`compat_chardev_major=1`): the script does not close it, so it stays live while nvidia_rs is
  loaded, and the capability nodes stay whichever of the control and UVM instances stops last. Once
  `rmmod` has removed the nvidia_rs nodes, a stale bind left on the path does not keep them either.
  An instance whose unbind fails (its bind is busy or covered) keeps its `/run/nvdriver/char` link,
  and while that bind is there the script finds the alias live and keeps the nodes. A stop without
  a claim puts the link back while the script finds the alias live (`--live`), and keeps it while
  the stock path is another device: containers find the node through it, whoever bound the path.
  Capability nodes an unbind kept for an alias that
  stays live, such as that bind or a `/dev/nvidiactl` the kernel made, are left to the next control
  or UVM bind, which takes them over, or to the next boot: after `rmmod` with both instances already
  stopped, no instance unbinds again to remove them, and they name a device number nvidia_rs has
  released, which another driver can take. Remove them by hand then (`rm -r /dev/nvidia-caps`).
  A busy control or UVM bind keeps its node with it: a program holding the node open keeps
  `rmmod nvidia_rs` from unloading it. As with the script alone, the major-195 nodes stay; with no
  driver behind them they fail to open (`ENXIO`), and the next bind brings those the script made in
  line with their node again. A start that fails before that leaves its node closed. A rebuild does
  not restart the units, which would unbind the nodes under running CUDA programs: a changed
  binding applies when the node next appears. The units have no start limit
  (`startLimitIntervalSec = 0`): each start follows its node appearing, and a node that comes back a few times in a row
  (`nvidia_rs` reloaded, a GPU bound to it again) would otherwise exceed systemd's default of five
  starts in ten seconds, and leave its stock path unbound while it is there. A start has five
  minutes (`TimeoutStartSec`), for a node that never finishes loading or a lock that is never let
  go; one cut short before it claims the stock path leaves the path as it is.
- The stock driver's device-file permissions, below.
- The `/dev/char` links `install.sh`'s udev rule publishes: `195:255`, `195:N`, `195:254` and
  `504:0`, pointing at the control, GPU, modeset and UVM nodes. NVML looks the nodes up through
  them, and without them `nvidia-smi` reports *GPU access blocked by the operating system*
  (#178).
- The firmware packs `install.sh` extracts for GV100, Maxwell and Pascal
  (`nvidia-rs/580.178.04/{gv100,gm20x,gp100,gp10x}.fw`), added to `hardware.firmware` next to the
  userspace's GSP firmware. `tools/extract_gv100_firmware.py` copies them unchanged out of the
  580.178.04 installer's `nv-kernel.o_binary`, whatever the userspace, so a 620 userspace also
  downloads that installer. The module adds the GSP firmware (`hardware.nvidia.package.firmware`)
  itself as well: the stock module installs it only with `hardware.nvidia.gsp.enable`, which a
  closed-module host can switch off, and nvidia_rs boots GSP-RM on Turing and newer either way.
  Ada (AD10x) also needs `nvidia/ad102/gsp/{bootloader,booter_load,booter_unload,scrubber}-580.bin`,
  which `install.sh` extracts (`tools/stage_ad102_firmware.sh`) and neither the flake nor the stock
  package provides: on an Ada host, write them with `tools/extract_gsp_boot_ucode.py --chip ad102`
  from the 580.178.04 installer's `kernel-open/nvidia/nv-kernel.o_binary`, and add a package that
  holds them under `lib/firmware/nvidia/ad102/gsp` to `hardware.firmware`.
- With `hardware.nvidia-container-toolkit.enable`, each bind and unbind also starts
  `nvdriver-cdi-refresh.service` as it exits, also when systemd stops it part way (`SIGTERM`),
  except while the system shuts down. The toolkit restarts its generator on the `nvidia`
  module's udev event, which `nvidia_rs` never sends. The refresh unit runs the generator's
  script into a directory of its own and moves the spec into `/run/cdi` once the script has
  succeeded, so a failed refresh leaves the last spec in place. It does not restart the
  generator, which would restart Docker or Podman (they require it). The bind does not wait for
  it: when a container does not find a GPU, check `systemctl status nvdriver-cdi-refresh.service`. With one start per node,
  binding several GPUs starts it more often than systemd's default start limit (five starts in
  ten seconds) allows, so the module turns that limit off for it (`startLimitIntervalSec = 0`).
  NVML in a container resolves the nodes through `/dev/char` too,
  and a container's own `/dev` has none (#159). The host's links are relative to the raw
  `nvidia-rs-*` nodes, which the CDI spec does not inject, so they would dangle in a container.
  Each bind therefore also writes an absolute link to the stock path
  (`195:255 -> /dev/nvidiactl`, `195:N -> /dev/nvidiaN`, `504:0 -> /dev/nvidia-uvm`) into
  `/run/nvdriver/char`, and each unbind removes it. The module adds that directory to
  `hardware.nvidia-container-toolkit.mounts` as the container's `/dev/char` (read-only,
  `nosuid`, `rbind`). `install.sh` instead patches the host's `/dev/char` into the spec that
  `nvidia-cdi-refresh.service` writes.

#### Device permissions

nvidia_rs creates its nodes `0666 root:root`, the stock driver's defaults. The stock driver takes
other permissions from its `NVreg_DeviceFileUID`, `NVreg_DeviceFileGID` and
`NVreg_DeviceFileMode` parameters, which `nvidia-modprobe` applies to the nodes it creates.
The module passes the ones set in `hardware.nvidia.moduleParams.nvidia` on to nvidia_rs, which
creates its nodes with that mode, or `0600` while an owner or group other than root is set, but
sets no owner or group itself. The module therefore also turns them into a udev rule for the
`nvidia-rs-*` nodes, the `/dev/nvidia-modeset` node `nvidia_rs_modeset` registers, and the
`/dev/nvidiactl` and `/dev/nvidiaN` nodes nvidia_rs registers itself with
`compat_chardev_major=1`, so that before the rule applies, a node gives no one access the rule
would not give. It reads each value as the stock driver does: one pair of double quotes around it
dropped (nixpkgs writes the value as it is), then after an optional `+`, `0x...` hexadecimal, a
leading `0` octal, anything else decimal. Evaluation fails on any other value, and on one that
does not fit in 32 bits. With `NVreg_ModifyDeviceFiles = 0`, `nvidia-modprobe` applies none of the
three and leaves the device files as they are, so the module passes none of them on and writes no
rule: the nodes keep `0666 root:root`, or what the host's own rules set. The stock paths are bound
and made as usual.

```nix
hardware.nvidia.moduleParams.nvidia = {
  NVreg_DeviceFileGID = 26; # the video group
  NVreg_DeviceFileMode = "0660";
};
```

The stock paths follow the nvidia_rs nodes. A bind mount is the node itself (a source that is a
symlink fails the bind: the bind would follow it, and an unbind could not tell that mount from
someone else's), and
`tools/bind_dev_nodes.sh` gives each major-195 node the mode and owner of the node it stands in
for: when it creates the node, and again at each bind, so a node left from earlier does not keep
another GPU's or an older policy's permissions. It never gives more access than either setting
allows on the way: it narrows the mode first, then changes the owner, then widens the mode, all from
one reading of the source, and does it again, up to three times, if the source has changed since. A
node it creates starts with no access at all, in a directory of the run's own in `/dev`
(`/dev/.nvdriver.XXXXXX`), which `mktemp -d` makes `0700 root:root` when the run's first node needs
it. The script records the directory, by its path and its identity (`stat -c %d:%i`), in
`/run/nvdriver/staging` before it makes a node there, and removes the directory and the record as
it exits. The node's record (below) is written next, as `pending`: the rename keeps the node's
inode, so the record already names the node that will be on the path. Only then do the binds of
the nvidia_rs node come off the stock path, so a node that cannot be made or recorded goes again
with its record, and leaves the path as it was. Once the binds are off, the node is renamed onto
the stock path, still with no access, and only there takes its source's mode and owner as they
are by then (udev's, below, where nvidia_rs has the number); its record then says it is open. If
the rename fails, the node and its record go, and the path shows what was beneath the binds. A node
that cannot take its mode and owner stays on the path with its `pending` record, with no access or
a mode its source had meanwhile, and the next bind sets it again. Once the rename is done, the
record of the node it replaced, if that was a node, goes. A run cut short can leave
the directory, with at most a node in it that only root can open, and the record of a node that has
gone, which names no node (below). The next `--bind` or `--unbind` removes the
directories `/run/nvdriver/staging` names, and only those. It leaves, with a warning, one that is
no longer a directory or not the directory of that identity, and a directory inside one, and
forgets them. One with something mounted on
it (checked first, since a mount shows another directory's identity), or whose mounts or identity
it cannot read, or that it cannot empty, it leaves in the file for a later run
to try again. A record that cannot be read or rewritten stays as it is, and no run makes a
major-195 node until it can; other binds and unbinds go on. A `/dev/.nvdriver*` that file does not name it does not touch. A run cut short
between `mktemp` and its line there leaves an empty directory that only root can enter, until
`/dev` goes at the next boot. While something else is mounted on the nvidia_rs node, its path shows
that file's mode and owner, so the script leaves the major-195 node as it is, and does not put a
new one on the path.

What the script finds at `/dev/nvidiactl` or `/dev/nvidiaN` decides what it does there. A character
node with the stock numbers (195:N) is aligned only if the script made it: it records each node it
makes in `/run/nvdriver/major` by a file named after the node's identity, its filesystem's device
number and its inode number (`stat -c %d:%i`), empty unless an unbind has closed the node (`closed`)
or a run that changed its mode was cut short (`pending`, counted as open). One without a record,
made by someone else or replaced since, keeps its mode and owner. devtmpfs numbers
its inodes from an increasing 32-bit counter, so a new node takes the identity of one that has gone
only once that counter wraps. Anything else, a node with another device number, a symlink or a
regular file, is replaced by a new 195:N node with its source's mode and owner, once the binds of
the nvidia_rs node on the path are taken off; a directory there fails the bind. Where nvidia_rs
registered a device for that number (`compat_chardev_major=1`, below), the new node takes udev's
mode and owner for the stock name instead. If
`udevadm` reports success but udev set no mode, the node keeps mode `0` while its record says it is
open, and no later bind replays the event: check the node's mode (`stat -c %a`), and run
`udevadm trigger --action=add /sys/dev/char/195:N` again if it is still `0` and the rules give it
another.
Someone else's mount on the stock path is never replaced: the bind fails, with the binds of the
node over or under it left in place, unless the mounted file is itself a node with the stock
numbers, which then keeps its mode and owner. The nodes nvidia_rs
registers itself with `compat_chardev_major=1` are the kernel's: udev sets their permissions from
the rules for their own names, and the script leaves them alone. udev does so when the device
appears, also for a node the script made at such a path before; if an instance's unbind has closed
that node since (while nvidia_rs had no device at that number: with one, the unbind removes the
node), or a run was cut short changing its mode, the next bind has udev apply the rules
through a replayed add event (`udevadm trigger --action=add`), so a rule limited to `ACTION=="add"`
counts as it did when the device appeared. The record then says the node is open again, whatever
mode the rules give it (`NVreg_DeviceFileMode=0` included); the bind fails if `udevadm` does, or
takes more than 30 seconds (the run holds its lock meanwhile), and the next one tries again.
A changed policy reaches the stock paths when their nodes next appear, at the latest at the next
boot. A udev rule of the host's own has to name the nvidia_rs nodes (`SUBSYSTEM=="misc",
KERNEL=="nvidia-rs-*"`). A rule for the stock names (`KERNEL=="nvidiactl"`,
`KERNEL=="nvidia[0-9]*"`) applies only to the nodes nvidia_rs registers with
`compat_chardev_major=1` (`SUBSYSTEM=="nvidia-rs-compat"`); otherwise the script creates those
paths, not udev. The rule reads the parameters only from `hardware.nvidia.moduleParams.nvidia`,
with `-` and `_` in their names read alike, as the kernel reads them (two names that differ only
there fail evaluation): evaluation also fails when `options nvidia ...` in
`boot.extraModprobeConfig` (read as kmod reads it: a backslash and a newline join two lines with
nothing in between) or `nvidia.NVreg_...` in
`boot.kernelParams` gives one of the four a value it does not have there. The capability nodes keep
the stock driver's fixed modes.

udev sets these permissions a moment after the kernel creates a node `0666`, and a program that
opens the node in between keeps the access it got. With `compat_chardev_major=1` that also holds for
the stock paths the kernel creates. The stock driver has no such gap, because `nvidia-modprobe`
creates its nodes with the configured permissions; closing it would take a change to nvidia_rs
(#1955). The module loads nvidia_rs at boot, before any user session starts, so on a running system
the gap opens when nvidia_rs is loaded again (`modprobe nvidia_rs`) or registers a GPU that appears
later (hotplug, or a GPU bound to it again). A GPU that takes the minor of one that went away can
also be opened through its stock path with the permissions of the one before, until that one's
instance has stopped and closed the path. That stop closes only a node the script made: one with the
stock numbers that was there before keeps its permissions, and so does its exposure. Where a stock
path is a bind mount (`runtime_engines=0`, or the UVM node), it shows the node that went away, with
its mode and owner, until that instance's stop takes the bind off; a device given the same number in
the meantime opens through it with those permissions. A host that
must not expose a GPU for those moments needs another access control in front of the nodes, such as
a device cgroup.

#### `/sys/module/nvidia` and `/sys/module/nvidia_uvm`

The kernel creates `/sys/module/<name>` only for a module with that name. nvidia_rs presents
`/sys/module/nvidia` itself, as a link to its own entry, whenever it holds the stock device
numbers. The stock userspace looks for `/sys/module/nvidia/initstate`: without it, the
`nvidia-modprobe` that libnvidia-ml runs makes NVML fail with *GPU access blocked by the
operating system* (#133). With `uvm_sysfs_compat=1`, which the module sets, nvidia_rs also
presents `/sys/module/nvidia_uvm`. CUDA 580.178.04 checks that `initstate` before it opens
`/dev/nvidia-uvm`, and otherwise falls back to the setuid `nvidia-modprobe`, which NixOS does not
install (#967).

### Options

```nix
inputs.nvdriver.lib.nvidiaPackage config.boot.kernelPackages {
  userspace = "580.178.04";  # default
}
```

`userspace` is the NVIDIA driver nvidia_rs is paired with. The flake pairs it with three of the
releases nvidia_rs implements: 580.178.04, 620.70.06 and 620.73.04. nvidia_rs also knows 580.196.07
and 620.85.02 (`src/nvidia/src/gpu/gsp_image.rs`), which have not been tried through the flake.
Evaluation fails with a message for anything else. It accepts:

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

Turing does not start on master yet. On the one Turing card tried through the flake (RTX 2070
SUPER, TU104), nvidia_rs stops before the GPU's firmware runs: it refuses the card's FWSEC
descriptor (`ga10x: VBIOS: FWSEC descriptor refused`). That happens before any file is loaded, so
the userspace version does not matter, and `install.sh` hits it too. Two known gaps (#236) would
stop that card next:

- nvidia_rs needs a BAR1 of at least 512 MiB. The 2070 SUPER's BAR1 is 256 MiB, and cannot be
  resized larger.
- Turing also loads `nvidia/tu102/gsp/booter_load-580.bin` and `booter_unload-580.bin`. Neither
  `install.sh` nor the flake installs them.

An RTX 2070 (TU106, 256 MiB BAR1) has run CUDA, Vulkan, OpenGL and a display on an integration
branch that stacks open pull requests on master; master alone does not reproduce that yet
([field report](FIELD-REPORT-rtx-2070-tu106-580-display-compute.md)).

Volta with CUDA 13 also needs [`volta-forever`](https://github.com/nbald/volta-forever).
`install.sh` installs it; the flake does not package it.

### Checking it after a reboot

```sh
lsmod | grep nvidia_rs
journalctl -k -b | grep -iE 'nvidia_rs|gsp'
ls -l /dev/nvidiactl /dev/nvidia[0-9]* /dev/nvidia-uvm /dev/nvidia-caps   # the stock paths
findmnt -l -o TARGET,SOURCE | grep -F /dev/nvidia      # bind mounts among them
ls -l /dev/char/195:* /dev/char/504:0                   # the links NVML resolves the nodes through
cat /sys/module/nvidia/initstate /sys/module/nvidia_uvm/initstate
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
| `checks.x86_64-linux.*` | both module builds, and `nixos-module`: a NixOS VM test (no GPU) that `nvidia_rs` loads through the stock names with its parameters; that the stock paths, capability nodes and `/sys/module` names are in place, with the stock device-file permissions, which nvidia_rs gets as parameters too (none with `NVreg_ModifyDeviceFiles=0`); that they go when `nvidia_rs` is unloaded and come back when it is loaded; that binding and unbinding leave other mounts on the stock paths alone, also one under which a bind of the node was propagated; that the bind units and the CDI refresh unit have no start limit, and that an unbind and then a bind each start the refresh unit and not the generator (both fail to write a spec without a GPU, so the spec itself is not checked); and that the GSP firmware (also with `gsp.enable` off) and the pre-GSP firmware packs are installed. Without KVM it runs under TCG and takes a few minutes. |
| `devShells.x86_64-linux.default` | the pinned toolchain from `rust-toolchain.toml`, Python, kmod, elfutils, pahole |

The kernel build reads the toolchain pin from `rust-toolchain.toml` (through
[rust-overlay](https://github.com/oxalica/rust-overlay)), adds the kernel arch's bare-metal
`core`, and runs the same `make modules` as everywhere else, including
`tools/check_kernel_module.py`. The Rust object is partially linked with GNU `ld`, as upstream
does, even on clang-built kernels. The modules land in `lib/modules/<version>/extra/nvdriver`.
The UVM and modeset bridges, which exist for stock companion modules, are not built.

Only `x86_64-linux` is wired up. `ARCH=arm64` builds upstream but has not been tried through Nix.

## Developing with Nix

```sh
nix develop              # toolchain, python3, kmod, elfutils, pahole
nix build .#nvdriver-modules
nix flake check
```

There is no `/lib/modules/$(uname -r)/build` on NixOS. In the dev shell, point the Makefile at
the `dev` output of a gcc-built kernel, such as the one the flake's checks use. Pass the shell's
`rustc` too: `utils.mk` asks rustup first, so a rustup install in `~/.cargo/bin` would otherwise
build with its toolchain instead.

```sh
kdev=$(nix build --no-link --print-out-paths .#nvdriver-modules.passthru.kernel.dev)
make modules RUSTC="$(command -v rustc)" KERNEL_OUTPUT=$kdev/lib/modules/$(ls $kdev/lib/modules)/build
```

The dev shell has no clang, so for a clang-built kernel (CachyOS and the like) build through
`lib.nvidiaPackage` instead. It uses the kernel's own toolchain.
