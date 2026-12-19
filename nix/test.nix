# NixOS VM test of the module wiring. The VMs have no NVIDIA GPU: nvidia_rs loads, registers its
# control and UVM nodes and owns nothing (as in tools/vm/run_guest.py), which is enough to
# check that the stock hardware.nvidia setup plus nixosModules.default loads it under the
# stock names, with its parameters, puts the nodes on /dev/nvidia* with the stock device-file
# permissions, and takes them off again when the nodes go away. `machine` uses the default
# userspace (580.178.04), the open-module setting (Turing and newer) and NVreg_DeviceFile*
# parameters; `stable` uses nixpkgs' 620 driver, which moves nvidia_rs to the other GSP-RM boot
# path, and the closed-module setting a Volta or older host uses, under which hardware.nvidia
# installs `mod`, not `open`, with GSP firmware switched off. `stable` also sets
# NVreg_ModifyDeviceFiles=0, under which an NVreg_DeviceFile* parameter applies to no node, and
# enables nvidia-container-toolkit; its CDI generator needs a GPU and fails here, but the script it
# runs shows whether /dev/char is in the spec's mounts, and the refresh unit's runs show in its unit.
{
  pkgs,
  nvdriver,
}: let
  node = open: args: extra: {
    config,
    lib,
    ...
  }: {
    imports = [nvdriver.nixosModules.default extra];

    # qemu-vm.nix pins videoDrivers to [ "modesetting" ] with mkVMOverride; at the same priority the
    # lists merge, which is enough to enable hardware.nvidia
    services.xserver.videoDrivers = lib.mkVMOverride ["nvidia"];
    hardware.nvidia.open = open;
    hardware.nvidia.package = nvdriver.lib.nvidiaPackage config.boot.kernelPackages args;
    hardware.nvdriver.moduleParams = {
      system_memory_pool_retain_mb = 0;
      # a string with a space is one parameter; no GPU reads it here
      NVreg_RegistryDwordsPerDevice = "RmNvdriverTest=1 two";
    };
    # an early-KMS host config: the stock names must drop out of the initrd, the rest stay
    boot.initrd.kernelModules = ["nvidia" "nvidia_modeset" "nvidia-uvm" "nvidia_drm" "dm_mod"];
  };

  # Run in a mount namespace of its own, whose mounts go with it. A mount that propagates to a path
  # where something is already mounted goes under it, and mountinfo lists it after the mount that is
  # now on it. /dev becomes a slave of a peer at /tmp/nvdriver-master, so a bind of the node made there
  # goes under the /dev/null mounted on /dev/nvidia-uvm; then the script unbinds and snapshots.
  tuckedMount = pkgs.writeShellScript "nvdriver-tucked-mount" ''
    set -e
    umount /dev/nvidia-uvm
    mount --make-shared /dev
    mkdir -p /tmp/nvdriver-master
    mount --bind /dev /tmp/nvdriver-master
    mount --make-slave /dev
    mount --bind /dev/null /dev/nvidia-uvm
    mount --bind /dev/nvidia-rs-uvm /tmp/nvdriver-master/nvidia-uvm
    echo "visible $(stat -c %t:%T /dev/nvidia-uvm)"
    echo "listed last $(findmnt -n -r -o FSROOT --mountpoint /dev/nvidia-uvm | tail -n 1)"
    NV_RS_UNBIND_KEEP_CAPS=1 bash ${../tools/bind_dev_nodes.sh} --unbind --only nvidia-uvm || echo "unbind failed"
    echo "visible $(stat -c %t:%T /dev/nvidia-uvm)"
    bash ${../tools/bind_dev_nodes.sh} --list-bound || echo "list-bound failed"
  '';

  # The config of a host built from node with the module extra.
  hostConfig = extra:
    (pkgs.nixos {
      imports = [(node true {} extra)];
      fileSystems."/" = {
        device = "/dev/null";
        fsType = "ext4";
      };
      boot.loader.grub.enable = false;
    })
    .config;
  # The messages of the assertions that fail on that host.
  failedAssertions = extra: map (a: a.message) (pkgs.lib.filter (a: !a.assertion) (hostConfig extra).assertions);
  deviceFileParams = {
    hardware.nvidia.moduleParams.nvidia.NVreg_DeviceFileGID = 26;
    # a line continued with a backslash is one line to modprobe, which joins a name split there; the
    # kernel drops the quotes, and reads - and _ alike in a name
    boot.extraModprobeConfig = "options nvidia NVreg_DeviceFileGID=\"26\" \\\n  \"NVreg_DeviceFile\\\nMode=0660\"";
    boot.kernelParams = ["\"nvidia.NVreg-DeviceFileUID=1\""];
  };
  # inside a quoted value, a permission parameter is part of that value
  quotedDeviceFileParam = {
    boot.extraModprobeConfig = "options nvidia NVreg_RegistryDwords=\"Foo=1; NVreg_DeviceFileMode=0600\"";
  };
  # nixpkgs writes a value as it is, and the kernel drops one pair of double quotes around it
  quotedDeviceFileValue = hostConfig {
    hardware.nvidia.moduleParams.nvidia = {
      NVreg_DeviceFileGID = "\"26\"";
      NVreg_DeviceFileMode = "\"0660\"";
    };
  };
  # a value with any other quote is not one the stock module can read
  strayQuote = mode: !(builtins.tryEval (hostConfig {hardware.nvidia.moduleParams.nvidia.NVreg_DeviceFileMode = mode;}).services.udev.extraRules).success;

  # Holds the script's lock until /run/nvdriver-release exists, for at most 60 seconds.
  holdLockUntilReleased = pkgs.writeShellScript "nvdriver-hold-lock-until-released" ''
    exec 8>/run/nvdriver/bind_dev_nodes.lock
    ${pkgs.util-linux}/bin/flock 8
    for _ in $(${pkgs.coreutils}/bin/seq 600); do
      [ ! -e /run/nvdriver-release ] || exit 0
      ${pkgs.coreutils}/bin/sleep 0.1
    done
  '';

  # Holds the script's lock until the unit $1 has ended a start with the status of a run that could not
  # have it (75), for at most 30 seconds, and lets it go before that unit's ExecStopPost= has waited
  # for it long.
  holdLockUntilRefused = pkgs.writeShellScript "nvdriver-hold-lock-until-refused" ''
    exec 8>/run/nvdriver/bind_dev_nodes.lock
    ${pkgs.util-linux}/bin/flock 8
    for _ in $(${pkgs.coreutils}/bin/seq 300); do
      [ "$(${pkgs.systemd}/bin/systemctl show -P ExecMainStatus "$1")" != 75 ] || exit 0
      ${pkgs.coreutils}/bin/sleep 0.1
    done
  '';
in
  pkgs.testers.runNixOSTest {
    # device-file parameters given past moduleParams.nvidia fail the build, unless moduleParams.nvidia has them
    name =
      assert failedAssertions {} == [];
      assert pkgs.lib.any (pkgs.lib.hasInfix "Set NVreg_DeviceFileMode=0660 NVreg_DeviceFileUID=1 there") (failedAssertions deviceFileParams);
      assert failedAssertions quotedDeviceFileParam == [];
      assert pkgs.lib.filter (a: !a.assertion) quotedDeviceFileValue.assertions == [];
      assert pkgs.lib.hasInfix "GROUP=\"26\", MODE=\"0660\"" quotedDeviceFileValue.services.udev.extraRules;
      assert pkgs.lib.hasInfix "NVreg_DeviceFileGID=26 NVreg_DeviceFileMode=432" quotedDeviceFileValue.boot.extraModprobeConfig;
      assert pkgs.lib.all strayQuote ["\"0660" "0660\"" "0\"66\"0" "\"\"0660\"\""];
      assert pkgs.lib.any (pkgs.lib.hasInfix "which modprobe and the kernel cannot pass on") (failedAssertions {
        hardware.nvdriver.moduleParams.registry_dwords = "a\"b";
      });
      assert pkgs.lib.any (pkgs.lib.hasInfix "which the kernel reads as one parameter") (failedAssertions {
        hardware.nvidia.moduleParams.nvidia = {
          NVreg-DeviceFileMode = "0600";
          NVreg_DeviceFileMode = "0660";
        };
      }); "nvdriver-nixos-module";

    nodes = {
      machine = node true {} ({lib, ...}: {
        # the video group, as the stock module reads its parameters: decimal, and octal with the sign
        # kstrtouint accepts
        hardware.nvidia.moduleParams.nvidia = {
          NVreg_DeviceFileGID = 26;
          NVreg_DeviceFileMode = "+0660";
        };
        # a host's own rule for a stock name nvidia_rs registers itself with compat_chardev_major=1,
        # for the device's appearance only
        services.udev.extraRules = lib.mkAfter ''
          ACTION=="add", SUBSYSTEM=="nvidia-rs-compat", KERNEL=="nvidiactl", MODE="0640"
        '';
      });
      stable = node false {userspace = "stable";} {
        hardware.nvidia-container-toolkit.enable = true;
        # with NVreg_ModifyDeviceFiles=0 the stock driver applies no device-file parameter
        hardware.nvidia.moduleParams.nvidia = {
          NVreg_ModifyDeviceFiles = 0;
          NVreg_DeviceFileMode = "0600";
        };
        # the stock module installs no GSP firmware then; nvidia_rs needs it all the same
        hardware.nvidia.gsp.enable = false;
      };
    };

    testScript = {nodes, ...}: let
      inherit (nodes.machine.hardware.nvidia.package) version;
      stableVersion = nodes.stable.hardware.nvidia.package.version;
    in ''
      def bind_unit(node):
          return f"\"$(systemd-escape --path --template=nvdriver-bind@.service /sys/devices/virtual/misc/{node})\""

      def mode_and_group(path):
          return f"stat -L -c '%a %g' {path}"

      # the UVM unit's claim of its current start, and a check that it has none from any start
      def uvm_claim(unit):
          return f"/run/nvdriver/claim/504:0.$(systemctl show -P InvocationID {unit})"
      no_uvm_claim = "test -z \"$(find /run/nvdriver/claim -name '504:0.*')\""

      def wait_for_binds(node, state):
          for name in ["nvidia-rs-rmapi-ctl", "nvidia-rs-uvm"]:
              node.wait_until_succeeds(f"systemctl show -P ActiveState {bind_unit(name)} | grep -x {state}")

      with subtest("the initrd keeps its modules but not the stock NVIDIA names"):
          initrd = ${builtins.toJSON (nodes.machine.boot.initrd.kernelModules ++ nodes.machine.boot.initrd.availableKernelModules)}
          assert "dm_mod" in initrd, initrd
          assert not any(m.replace("-", "_").startswith("nvidia") for m in initrd), initrd

      start_all()
      machine.wait_for_unit("multi-user.target")
      stable.wait_for_unit("multi-user.target")

      with subtest("nvidia_rs is loaded through the stock module names, with its parameters"):
          machine.succeed("systemctl is-active systemd-modules-load.service")
          machine.succeed("lsmod | grep -w nvidia_rs")
          machine.fail("lsmod | grep -w nvidia")
          machine.succeed("modprobe nvidia && modprobe nvidia_uvm && modprobe nvidia_drm")
          machine.succeed("lsmod | grep -w nvidia_rs")
          machine.succeed("grep -x '${version}' /sys/module/nvidia_rs/parameters/driver_version")
          machine.succeed("grep -x 580 /sys/module/nvidia_rs/parameters/gsp_abi")
          machine.succeed("grep -x Y /sys/module/nvidia_rs/parameters/ga10x_gsp")
          machine.succeed("grep -x '[*]' /sys/module/nvidia_rs/parameters/pci_target")
          machine.succeed("grep -x Y /sys/module/nvidia_rs/parameters/runtime_engines")
          machine.succeed("grep -x Y /sys/module/nvidia_rs/parameters/uvm_sysfs_compat")
          machine.succeed("grep -x 0 /sys/module/nvidia_rs/parameters/system_memory_pool_retain_mb")
          machine.succeed("grep -x 'RmNvdriverTest=1 two' /sys/module/nvidia_rs/parameters/NVreg_RegistryDwordsPerDevice")

      with subtest("a 620 userspace selects gsp_abi=620 and leaves the ga10x path"):
          stable.succeed("lsmod | grep -w nvidia_rs")
          stable.succeed("grep -x '${stableVersion}' /sys/module/nvidia_rs/parameters/driver_version")
          stable.succeed("grep -x 620 /sys/module/nvidia_rs/parameters/gsp_abi")
          stable.succeed("grep -x N /sys/module/nvidia_rs/parameters/ga10x_gsp")

      with subtest("nvidia_rs presents the stock module names CUDA and NVML check"):
          machine.succeed("grep -x live /sys/module/nvidia/initstate")
          machine.succeed("grep -x live /sys/module/nvidia_uvm/initstate")

      with subtest("the stock paths open the nvidia_rs nodes"):
          # the units have bound both nodes, capability nodes and permissions included
          wait_for_binds(machine, "active")
          # nvidia_rs owns major 195 here, so /dev/nvidiactl is a node of its own: NVML checks the major
          machine.succeed("test \"$(stat -c '%F %t:%T' /dev/nvidiactl)\" = 'character special file c3:ff'")
          machine.fail("mountpoint -q /dev/nvidiactl")
          machine.succeed("findmnt -n -o SOURCE /dev/nvidia-uvm | grep -F '[/nvidia-rs-uvm]'")
          machine.succeed("test -c /dev/nvidia-uvm")
          for cap, mode in [("1", "400"), ("2", "444"), ("4323", "400")]:
              machine.succeed(f"test \"$(stat -c '%F %a' /dev/nvidia-caps/nvidia-cap{cap})\" = 'character special file {mode}'")
          for node in ["nvidia-rs-rmapi-ctl", "nvidia-rs-uvm"]:
              machine.succeed(f"systemctl show -P Result {bind_unit(node)} | grep -x success")

      with subtest("the stock device-file parameters set the nodes' permissions, stock paths included"):
          for path in ["/dev/nvidia-rs-rmapi-ctl", "/dev/nvidiactl", "/dev/nvidia-rs-uvm", "/dev/nvidia-uvm"]:
              machine.succeed(f"test \"$({mode_and_group(path)})\" = '660 26'")
          # nvidia_rs gets them too, for the mode it makes its nodes with
          for param, value in [("UID", "0"), ("GID", "26"), ("Mode", "432")]:
              machine.succeed(f"grep -x {value} /sys/module/nvidia_rs/parameters/NVreg_DeviceFile{param}")
          # with NVreg_ModifyDeviceFiles=0 they are not applied, and the nodes keep the stock default
          wait_for_binds(stable, "active")
          for path in ["/dev/nvidia-rs-rmapi-ctl", "/dev/nvidiactl"]:
              stable.succeed(f"test \"$({mode_and_group(path)})\" = '666 0'")
          stable.succeed("grep -x 438 /sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode")

      with subtest("a bind leaves someone else's mount on a stock path, and fails"):
          # /dev/nvidiactl is a major-195 node of the script's own
          machine.succeed("mount --bind /dev/null /dev/nvidiactl")
          machine.fail(f"systemctl restart {bind_unit('nvidia-rs-rmapi-ctl')}")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidiactl | tail -n 1 | grep -x /null")
          machine.succeed("umount /dev/nvidiactl")
          machine.succeed(f"systemctl restart {bind_unit('nvidia-rs-rmapi-ctl')}")
          # /dev/nvidia-uvm is a bind of /dev/nvidia-rs-uvm, which joins /dev's shared peer group, so a
          # mount made over that bind also covers the node itself through mount propagation (the
          # subtest on covered binds below). Here the mount is on the stock path without our bind
          # under it, as when it was there before the node came.
          uvm_unit = bind_unit("nvidia-rs-uvm")
          machine.succeed(f"systemctl stop {uvm_unit}")
          machine.succeed("test ! -e /dev/nvidia-uvm")
          machine.succeed("touch /dev/nvidia-uvm && mount --bind /dev/null /dev/nvidia-uvm")
          machine.fail(f"systemctl start {uvm_unit}")
          machine.succeed("test \"$(findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm)\" = /null")
          machine.succeed("umount /dev/nvidia-uvm && rm /dev/nvidia-uvm")
          machine.succeed(f"systemctl start {uvm_unit}")
          machine.succeed("test \"$(stat -c '%F %t:%T' /dev/nvidiactl)\" = 'character special file c3:ff'")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '660 26'")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | grep -x /nvidia-rs-uvm")

      with subtest("a bind aligns the major-195 nodes the script made, and only those"):
          ctl_unit = bind_unit("nvidia-rs-rmapi-ctl")
          no_staging = "test -z \"$(find /dev -maxdepth 1 -name '.nvdriver*')\" -a ! -e /run/nvdriver/staging"
          # each run made its nodes in a directory of its own and removed it as it exited, the run
          # that failed on someone else's mount above included
          machine.succeed(no_staging)
          # the script's own node, changed since, follows its node again; a staging directory a run cut
          # short left goes with its record, though no node is made this time, and a directory the
          # record does not name stays
          machine.succeed("chmod 600 /dev/nvidiactl && mkdir -m 700 /dev/.nvdriver.Left01 /dev/.nvdriver")
          machine.succeed("mknod -m 666 /dev/.nvdriver.Left01/nvidiactl c 195 255 && mknod -m 666 /dev/.nvdriver/nvidiactl c 195 255")
          machine.succeed("echo \"/dev/.nvdriver.Left01 $(stat -c %d:%i /dev/.nvdriver.Left01) $(stat -c %d:%i /dev)\" > /run/nvdriver/staging")
          machine.succeed(f"systemctl restart {ctl_unit}")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '660 26'")
          machine.succeed("test ! -e /dev/.nvdriver.Left01 -a ! -e /run/nvdriver/staging -a -c /dev/.nvdriver/nvidiactl")
          machine.succeed("rm -r /dev/.nvdriver")
          # a matching node someone else made at the path keeps its mode and owner
          machine.succeed("rm /dev/nvidiactl && mknod -m 644 /dev/nvidiactl c 195 255")
          machine.succeed(f"systemctl restart {ctl_unit}")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '644 0'")
          # once it is gone, the script makes its own again, recorded by its inode
          machine.succeed("rm /dev/nvidiactl")
          machine.succeed(f"systemctl restart {ctl_unit}")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '660 26'")
          machine.succeed(no_staging)
          machine.succeed("test -f \"/run/nvdriver/major/$(stat -c %d:%i /dev/nvidiactl)\"")

      with subtest("a run of the script waits for another one, inside the unit's own lock"):
          ctl_unit = bind_unit("nvidia-rs-rmapi-ctl")
          machine.succeed("systemd-run --unit=nvdriver-hold-lock ${holdLockUntilReleased}")
          machine.wait_until_fails("flock -n /run/nvdriver/bind_dev_nodes.lock true")
          machine.succeed(f"systemctl restart --no-block {ctl_unit}")
          # the restart stays queued while the lock is held
          machine.succeed("sleep 2")
          machine.succeed(f"systemctl list-jobs --no-legend | grep -F {ctl_unit}")
          machine.succeed("touch /run/nvdriver-release")
          machine.wait_until_fails(f"systemctl list-jobs --no-legend | grep -F {ctl_unit}", timeout=30)
          machine.succeed(f"systemctl is-active {ctl_unit}")
          machine.succeed(f"systemctl show -P Result {ctl_unit} | grep -x success")
          # a start asked for while the stop waits, as when the node comes back, runs once it is done
          machine.succeed("rm /run/nvdriver-release")
          machine.succeed("systemd-run --unit=nvdriver-hold-lock-again ${holdLockUntilReleased}")
          machine.wait_until_fails("flock -n /run/nvdriver/bind_dev_nodes.lock true")
          machine.succeed(f"systemctl stop --no-block {ctl_unit}")
          machine.wait_until_succeeds(f"systemctl show -P ActiveState {ctl_unit} | grep -x deactivating")
          machine.succeed(f"systemctl start --no-block {ctl_unit}")
          machine.succeed("touch /run/nvdriver-release")
          machine.wait_until_fails(f"systemctl list-jobs --no-legend | grep -F {ctl_unit}", timeout=30)
          machine.succeed(f"systemctl is-active {ctl_unit}")
          machine.succeed(f"systemctl show -P Result {ctl_unit} | grep -x success")
          machine.succeed("test -c /dev/nvidiactl -a -c /dev/nvidia-caps/nvidia-cap1")

      with subtest("a start that cannot have the script's lock leaves the stock path as it finds it"):
          uvm_unit = bind_unit("nvidia-rs-uvm")
          # a plain stop unbinds the path, and a run by hand binds it again
          machine.succeed(f"systemctl stop {uvm_unit}")
          machine.succeed("test ! -e /dev/nvidia-uvm")
          machine.succeed("bash ${../tools/bind_dev_nodes.sh} --bind --only nvidia-uvm")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | grep -x /nvidia-rs-uvm")
          # The unit's start waits 2 seconds (through the manager's environment, which the module does
          # not set) for a lock held until that start has failed. Its run of the script creates no
          # claim then, so the stop that follows leaves the path to the run by hand.
          machine.succeed("systemctl set-environment NV_RS_BIND_LOCK_WAIT=2")
          machine.succeed(f"systemd-run --unit=nvdriver-hold-lock-refused ${holdLockUntilRefused} {uvm_unit}")
          machine.wait_until_fails("flock -n /run/nvdriver/bind_dev_nodes.lock true")
          machine.fail(f"systemctl start {uvm_unit}")
          machine.succeed("systemctl unset-environment NV_RS_BIND_LOCK_WAIT")
          machine.succeed(f"systemctl show -P ExecMainStatus {uvm_unit} | grep -x 75")
          machine.wait_until_succeeds(f"journalctl -u {uvm_unit} | grep -F 'leaving nvidia-uvm as it is'")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | grep -x /nvidia-rs-uvm")
          # once it can have the lock, the unit takes the path over again
          machine.succeed(f"systemctl start {uvm_unit}")
          machine.succeed(f"systemctl show -P Result {uvm_unit} | grep -x success")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | grep -x /nvidia-rs-uvm")

      with subtest("a start stopped while it waits for the unit's lock leaves the stock path as it finds it"):
          uvm_unit = bind_unit("nvidia-rs-uvm")
          machine.succeed(f"systemctl stop {uvm_unit}")
          machine.succeed("bash ${../tools/bind_dev_nodes.sh} --bind --only nvidia-uvm")
          # the start waits for the wrapper's lock and is stopped there; its ExecStopPost= waits for
          # the lock too, and once it has it finds no claim
          machine.succeed("systemd-run --unit=nvdriver-hold-unit-lock ${pkgs.util-linux}/bin/flock /run/nvdriver/lock ${pkgs.coreutils}/bin/sleep infinity")
          machine.wait_until_fails("flock -n /run/nvdriver/lock true")
          machine.succeed(f"systemctl start --no-block {uvm_unit}")
          machine.wait_until_succeeds(f"systemctl show -P ActiveState {uvm_unit} | grep -x activating")
          machine.succeed(f"systemctl stop --no-block {uvm_unit}")
          machine.wait_until_succeeds(f"systemctl show -P ActiveState {uvm_unit} | grep -x deactivating")
          machine.succeed("systemctl stop nvdriver-hold-unit-lock.service")
          machine.wait_until_succeeds(f"systemctl show -P ActiveState {uvm_unit} | grep -Ex 'inactive|failed'")
          machine.succeed(no_uvm_claim)
          # the path opens the node, made by hand or not, so containers find it through the link again
          machine.succeed("test \"$(readlink /run/nvdriver/char/504:0)\" = /dev/nvidia-uvm")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | grep -x /nvidia-rs-uvm")
          machine.succeed(f"systemctl start {uvm_unit}")
          machine.succeed(f"systemctl show -P Result {uvm_unit} | grep -x success")
          machine.succeed(f"test -e {uvm_claim(uvm_unit)} -a -L /run/nvdriver/char/504:0")

      with subtest("a start stopped before the unit's lock leaves a bind put right by hand after a failed stop"):
          uvm_unit = bind_unit("nvidia-rs-uvm")
          earlier = f"/run/nvdriver/claim/504:0.{machine.succeed(f'systemctl show -P InvocationID {uvm_unit}').strip()}"
          machine.succeed(f"test -e {earlier}")
          # a program holding the stock path open makes the unit's unbind fail: it keeps its link, and
          # its claim goes
          machine.succeed("systemd-run --unit=nvdriver-hold-uvm-open -p Type=exec -p TimeoutStartSec=10 -p StandardInput=file:/dev/nvidia-uvm sleep infinity")
          machine.wait_until_succeeds("systemctl is-active nvdriver-hold-uvm-open.service")
          machine.execute(f"systemctl stop {uvm_unit}")
          machine.fail(f"systemctl show -P Result {uvm_unit} | grep -x success")
          machine.succeed(no_uvm_claim)
          machine.succeed("test -L /run/nvdriver/char/504:0")
          # once the path is free, runs by hand put it right: a new bind in place of the old one
          machine.succeed("systemctl stop nvdriver-hold-uvm-open.service")
          machine.succeed("bash ${../tools/bind_dev_nodes.sh} --unbind --only nvidia-uvm")
          machine.succeed("test ! -e /dev/nvidia-uvm")
          machine.succeed("bash ${../tools/bind_dev_nodes.sh} --bind --only nvidia-uvm")
          # the next start is stopped while it waits for the wrapper's lock. A claim an earlier start
          # left (one whose unbind was killed, say) is not this start's: its ExecStopPost= leaves the
          # bind made by hand, which the script finds live, and the link containers find it through
          machine.succeed(f"touch {earlier}")
          machine.succeed("systemd-run --unit=nvdriver-hold-unit-lock-again ${pkgs.util-linux}/bin/flock /run/nvdriver/lock ${pkgs.coreutils}/bin/sleep infinity")
          machine.wait_until_fails("flock -n /run/nvdriver/lock true")
          machine.succeed(f"systemctl start --no-block {uvm_unit}")
          machine.wait_until_succeeds(f"systemctl show -P ActiveState {uvm_unit} | grep -x activating")
          machine.succeed(f"systemctl stop --no-block {uvm_unit}")
          machine.wait_until_succeeds(f"systemctl show -P ActiveState {uvm_unit} | grep -x deactivating")
          machine.succeed("systemctl stop nvdriver-hold-unit-lock-again.service")
          machine.wait_until_succeeds(f"systemctl show -P ActiveState {uvm_unit} | grep -Ex 'inactive|failed'")
          machine.succeed("test -L /run/nvdriver/char/504:0")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | grep -x /nvidia-rs-uvm")
          machine.succeed(f"rm {earlier}")
          # once it can have the lock, the unit takes the path over again
          machine.succeed(f"systemctl start {uvm_unit}")
          machine.succeed(f"systemctl show -P Result {uvm_unit} | grep -x success")
          machine.succeed(f"test -e {uvm_claim(uvm_unit)} -a -L /run/nvdriver/char/504:0")

      with subtest("a node that comes back quickly is bound each time: the units have no start limit"):
          ctl_unit = bind_unit("nvidia-rs-rmapi-ctl")
          machine.succeed(f"systemctl show -P StartLimitIntervalUSec {ctl_unit} | grep -x 0")
          machine.succeed(f"for i in $(seq 8); do systemctl restart {ctl_unit} || exit 1; done")
          machine.succeed(f"systemctl show -P Result {ctl_unit} | grep -x success")

      with subtest("the /dev/char names NVML resolves point at the nvidia_rs nodes"):
          machine.wait_until_succeeds("test \"$(readlink -f /dev/char/195:255)\" = /dev/nvidia-rs-rmapi-ctl")
          machine.wait_until_succeeds("test \"$(readlink -f /dev/char/504:0)\" = /dev/nvidia-rs-uvm")

      with subtest("the container /dev/char links name the stock paths the CDI spec injects"):
          machine.wait_until_succeeds("test \"$(readlink /run/nvdriver/char/195:255)\" = /dev/nvidiactl")
          machine.wait_until_succeeds("test \"$(readlink /run/nvdriver/char/504:0)\" = /dev/nvidia-uvm")

      with subtest("the CDI spec mounts them as the container's /dev/char"):
          stable.succeed("test -d /run/nvdriver/char")
          stable.succeed(
              "grep -F 'additionalMount \"/run/nvdriver/char\" \"/dev/char\"' "
              "\"$(systemctl show -P ExecStart nvidia-container-toolkit-cdi-generator.service"
              " | grep -o '/nix/store/[^ ;]*' | head -n 1)\""
          )

      with subtest("a bind refreshes the CDI spec without restarting the generator, and bursts hit no start limit"):
          generator = "nvidia-container-toolkit-cdi-generator.service"
          refresh = "nvdriver-cdi-refresh.service"
          # a refresh that has run, with none queued (the binds at boot ask for theirs without waiting),
          # other than the one before; generation fails on this VM, which has no GPU
          def refresh_after(run):
              stable.wait_until_succeeds(f"! systemctl list-jobs --no-legend {refresh} | grep -q ."
                                         f" && run=$(systemctl show -P InvocationID {refresh}) && test \"$run\" != '{run}'"
                                         f" && systemctl show -P ActiveState {refresh} | grep -Ex 'inactive|failed'")
              return stable.succeed(f"systemctl show -P InvocationID {refresh}").strip()
          generator_run = stable.succeed(f"systemctl show -P InvocationID {generator}").strip()
          # the boot's refreshes first, then the unbind's, so that each is told apart from the next
          refresh_run = refresh_after("none")
          stable.succeed(f"systemctl stop {bind_unit('nvidia-rs-uvm')}")
          refresh_run = refresh_after(refresh_run)
          stable.succeed(f"systemctl start {bind_unit('nvidia-rs-uvm')}")
          refresh_after(refresh_run)
          stable.succeed(f"test \"$(systemctl show -P InvocationID {generator})\" = '{generator_run}'")
          stable.succeed(f"systemctl show -P StartLimitIntervalUSec {refresh} | grep -x 0")
          stable.succeed(f"for i in $(seq 8); do systemctl restart {refresh} || true; done")
          stable.fail(f"systemctl show -P Result {refresh} | grep -x start-limit-hit")

      with subtest("the firmware nvidia_rs asks for is installed"):
          machine.succeed("test -e \"$(cat /sys/module/firmware_class/parameters/path)/nvidia/${version}/gsp_tu10x.bin\"")
          # with hardware.nvidia.gsp.enable = false
          stable.succeed("test -e \"$(cat /sys/module/firmware_class/parameters/path)/nvidia/${stableVersion}/gsp_tu10x.bin\"")
          # the pre-GSP packs come from the 580.178.04 installer whatever the userspace
          for node in [machine, stable]:
              for pack in ["gv100", "gm20x", "gp100", "gp10x"]:
                  node.succeed(f"test -s \"$(cat /sys/module/firmware_class/parameters/path)/nvidia-rs/580.178.04/{pack}.fw\"")

      with subtest("the control and UVM units share the capability nodes"):
          machine.succeed(f"systemctl stop {bind_unit('nvidia-rs-uvm')}")
          machine.fail("mountpoint -q /dev/nvidia-uvm")
          machine.succeed("test -c /dev/nvidia-caps/nvidia-cap1")
          # the last of the two to stop removes them, though both nodes are still there
          machine.succeed(f"systemctl stop {bind_unit('nvidia-rs-rmapi-ctl')}")
          machine.succeed("test ! -e /dev/nvidia-caps")
          # the control unit's stop leaves /dev/nvidiactl, the script's major-195 node, with no access
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '0 26'")
          machine.succeed(f"systemctl start {bind_unit('nvidia-rs-rmapi-ctl')} {bind_unit('nvidia-rs-uvm')}")
          machine.succeed("test -c /dev/nvidia-caps/nvidia-cap1")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '660 26'")
          machine.succeed("findmnt -n -o SOURCE /dev/nvidia-uvm | grep -F '[/nvidia-rs-uvm]'")

      with subtest("an unbind leaves another mount on the stock path, and the bind it covers"):
          machine.succeed("mount --bind /dev/null /dev/nvidia-uvm")
          # it propagates from our bind, a peer of /dev's mount, onto the node itself
          machine.succeed("test \"$(findmnt -n -o FSROOT --mountpoint /dev/nvidia-rs-uvm)\" = /null")
          machine.succeed(f"systemctl stop {bind_unit('nvidia-rs-rmapi-ctl')}")
          machine.execute(f"systemctl stop {bind_unit('nvidia-rs-uvm')}")
          machine.fail(f"systemctl show -P Result {bind_unit('nvidia-rs-uvm')} | grep -x success")
          # the UVM unit's bind is still there under it: the unit keeps its link, and the capability
          # nodes stay
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | tail -n 1 | grep -x /null")
          machine.succeed("test -L /run/nvdriver/char/504:0")
          machine.succeed("test -c /dev/nvidia-caps/nvidia-cap1")
          # nor does a bind take the covered node for the live device, though both paths now show
          # /dev/null's numbers. That start keeps and changes nothing, so it claims nothing: its stop
          # leaves the path, the capability nodes and the link
          machine.fail(f"systemctl start {bind_unit('nvidia-rs-uvm')}")
          machine.succeed(f"journalctl -b -u {bind_unit('nvidia-rs-uvm')} | grep -F 'cannot use /dev/nvidia-rs-uvm: the mount'")
          machine.succeed(no_uvm_claim)
          machine.succeed("test -L /run/nvdriver/char/504:0")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | tail -n 1 | grep -x /null")
          machine.succeed("test -c /dev/nvidia-caps/nvidia-cap1")
          # once that mount is gone (from the node too), the unit's next start takes its bind over,
          # and its unbind removes the bind, its link and the capability nodes: /dev/nvidiactl, the
          # script's major-195 node, outlives the control unit's unbind with no access, and is not live
          machine.succeed("umount /dev/nvidia-uvm")
          machine.fail("mountpoint -q /dev/nvidia-rs-uvm")
          machine.succeed(f"systemctl start {bind_unit('nvidia-rs-uvm')}")
          machine.succeed(f"systemctl stop {bind_unit('nvidia-rs-uvm')}")
          machine.fail("mountpoint -q /dev/nvidia-uvm")
          machine.succeed("test ! -L /run/nvdriver/char/504:0")
          machine.succeed("test -c /dev/nvidiactl -a ! -e /dev/nvidia-caps")
          machine.succeed(f"systemctl start {bind_unit('nvidia-rs-rmapi-ctl')} {bind_unit('nvidia-rs-uvm')}")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | grep -x /nvidia-rs-uvm")
          machine.succeed("test -c /dev/nvidia-caps/nvidia-cap1")

      with subtest("a unit whose unbind fails keeps its share of the capability nodes"):
          # a program holding the stock path open keeps it from being unmounted
          machine.succeed("systemd-run --unit=nvdriver-hold-uvm -p Type=exec -p TimeoutStartSec=10 -p StandardInput=file:/dev/nvidia-uvm sleep infinity")
          machine.wait_until_succeeds("systemctl is-active nvdriver-hold-uvm.service")
          machine.execute(f"systemctl stop {bind_unit('nvidia-rs-uvm')}")
          machine.fail(f"systemctl show -P Result {bind_unit('nvidia-rs-uvm')} | grep -x success")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | grep -x /nvidia-rs-uvm")
          machine.succeed("test -L /run/nvdriver/char/504:0")
          # the control unit stopping after it leaves the nodes to it, while that bind is live
          machine.succeed(f"systemctl stop {bind_unit('nvidia-rs-rmapi-ctl')}")
          machine.succeed("test -c /dev/nvidia-caps/nvidia-cap1")
          # and its next unbind, once the stock path is free, removes them: /dev/nvidiactl, which the
          # control unit's unbind left with no access, is not live
          machine.succeed("systemctl stop nvdriver-hold-uvm.service")
          machine.succeed(f"systemctl start {bind_unit('nvidia-rs-uvm')}")
          machine.succeed(f"systemctl stop {bind_unit('nvidia-rs-uvm')}")
          machine.fail("mountpoint -q /dev/nvidia-uvm")
          machine.succeed("test ! -e /dev/nvidia-caps -a ! -L /run/nvdriver/char/504:0")
          machine.succeed(f"systemctl start {bind_unit('nvidia-rs-rmapi-ctl')} {bind_unit('nvidia-rs-uvm')}")
          machine.succeed("findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm | grep -x /nvidia-rs-uvm")
          machine.succeed("test -c /dev/nvidia-caps/nvidia-cap1")

      with subtest("the visible mount at a stock path is the top of its stack, not the last one listed"):
          out = machine.succeed("unshare -m ${tuckedMount} 2>&1")
          # mountinfo lists the node's bind last, though the path opens the /dev/null mounted on it
          assert "visible 1:3\nlisted last /nvidia-rs-uvm\n" in out, out
          # the unbind finds the bind covered and unmounts nothing, and the snapshot refuses the path
          assert "/null covers it\nunbind failed\nvisible 1:3\n" in out, out
          assert "refusing unrelated mount at /dev/nvidia-uvm\nlist-bound failed\n" in out, out
          # the namespace's mounts went with it
          machine.succeed("test \"$(findmnt -n -o FSROOT --mountpoint /dev/nvidia-uvm)\" = /nvidia-rs-uvm")

      def unload_nvidia_rs():
          machine.succeed("rmmod nvidia_rs")
          wait_for_binds(machine, "inactive")

      def load_nvidia_rs(params=""):
          machine.succeed(f"modprobe nvidia_rs {params}")
          wait_for_binds(machine, "active")

      with subtest("the stock paths go with the nodes and come back with them"):
          unload_nvidia_rs()
          machine.fail("mountpoint -q /dev/nvidia-uvm")
          machine.succeed("test ! -e /dev/nvidia-uvm -a ! -e /dev/nvidia-caps")
          machine.succeed("test ! -L /run/nvdriver/char/195:255 -a ! -L /run/nvdriver/char/504:0")
          load_nvidia_rs()
          machine.succeed("findmnt -n -o SOURCE /dev/nvidia-uvm | grep -F '[/nvidia-rs-uvm]'")
          machine.succeed("test -c /dev/nvidia-caps/nvidia-cap1")
          machine.succeed("test \"$(readlink /run/nvdriver/char/195:255)\" = /dev/nvidiactl")
          machine.succeed("test \"$(readlink /run/nvdriver/char/504:0)\" = /dev/nvidia-uvm")

      with subtest("the stock device-file parameters reach the nodes nvidia_rs registers itself"):
          unload_nvidia_rs()
          # the script's major-195 node outlives the unbind, and devtmpfs leaves an existing node alone
          machine.succeed("rm /dev/nvidiactl")
          load_nvidia_rs("compat_chardev_major=1")
          machine.succeed("udevadm info -q property -n /dev/nvidiactl | grep -x SUBSYSTEM=nvidia-rs-compat")
          # the host's rule for the name comes after the module's
          machine.wait_until_succeeds(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '640 26'")
          # the kernel made this node and udev set it: a bind leaves it so
          machine.succeed(f"systemctl restart {bind_unit('nvidia-rs-rmapi-ctl')}")
          machine.succeed(f"systemctl show -P Result {bind_unit('nvidia-rs-rmapi-ctl')} | grep -x success")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '640 26'")
          # it stays live once both units have stopped, whichever goes last, and so do the capability nodes
          machine.succeed(f"systemctl stop {bind_unit('nvidia-rs-uvm')}")
          machine.succeed(f"systemctl stop {bind_unit('nvidia-rs-rmapi-ctl')}")
          machine.succeed("test -c /dev/nvidia-caps/nvidia-cap1")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '640 26'")
          machine.succeed(f"systemctl start {bind_unit('nvidia-rs-rmapi-ctl')} {bind_unit('nvidia-rs-uvm')}")
          # a node the script makes in place of a missing one takes udev's mode for the stock name too,
          # not that of the nvidia_rs node (660)
          machine.succeed("rm /dev/nvidiactl")
          machine.succeed(f"systemctl restart {bind_unit('nvidia-rs-rmapi-ctl')}")
          machine.succeed(f"systemctl show -P Result {bind_unit('nvidia-rs-rmapi-ctl')} | grep -x success")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '640 26'")
          machine.succeed("record=$(cat \"/run/nvdriver/major/$(stat -c %d:%i /dev/nvidiactl)\") && test -z \"$record\"")
          # each bind waited for that device and found it
          machine.fail("journalctl -b -u 'nvdriver-bind@*' | grep -F 'no stock-named device'")
          # devtmpfs removes the node it made, and the script makes its own again
          unload_nvidia_rs()
          load_nvidia_rs()
          machine.succeed("test \"$(stat -c '%F %t:%T' /dev/nvidiactl)\" = 'character special file c3:ff'")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '660 26'")
          # udev sets the mode of that node, still the script's, from the rules for its stock name
          # when the device appears. A stop removes it, so that no udev event for that device, queued
          # or replayed, gives it a mode again, and the next start makes it again
          unload_nvidia_rs()
          load_nvidia_rs("compat_chardev_major=1")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '640 26'")
          machine.succeed(f"systemctl stop {bind_unit('nvidia-rs-rmapi-ctl')}")
          machine.succeed("test ! -e /dev/nvidiactl")
          machine.succeed("udevadm trigger --action=add --settle /sys/dev/char/195:255")
          machine.succeed("test ! -e /dev/nvidiactl")
          machine.succeed(f"systemctl start {bind_unit('nvidia-rs-rmapi-ctl')}")
          machine.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '640 26'")
          unload_nvidia_rs()
          load_nvidia_rs()

      with subtest("with no rule for the stock names, udev reopens a closed node with the kernel's mode"):
          stable.succeed("rmmod nvidia_rs")
          wait_for_binds(stable, "inactive")
          stable.succeed("modprobe nvidia_rs compat_chardev_major=1")
          wait_for_binds(stable, "active")
          # the script's node, which the unbind closed, has udev's default from the kernel's 0666
          stable.succeed("udevadm info -q property -n /dev/nvidiactl | grep -x SUBSYSTEM=nvidia-rs-compat")
          stable.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '666 0'")
          stable.succeed(f"systemctl stop {bind_unit('nvidia-rs-rmapi-ctl')}")
          stable.succeed("test ! -e /dev/nvidiactl")
          stable.succeed(f"systemctl start {bind_unit('nvidia-rs-rmapi-ctl')}")
          stable.succeed(f"test \"$({mode_and_group('/dev/nvidiactl')})\" = '666 0'")
          stable.succeed("rmmod nvidia_rs")
          wait_for_binds(stable, "inactive")
          stable.succeed("modprobe nvidia_rs")
          wait_for_binds(stable, "active")

      with subtest("the other modules are installed, not loaded, and load when named"):
          machine.succeed("modinfo -n nvidia_rs_modeset nvidia_rs_drm nvidia_rs_peermem")
          machine.fail("lsmod | grep -E '^nvidia_rs_(modeset|drm|peermem) '")
          machine.succeed("modprobe nvidia_rs_modeset && modprobe nvidia_rs_drm && modprobe nvidia_rs_peermem")
          machine.succeed("lsmod | grep -E '^nvidia_rs_peermem '")
          machine.succeed("test -c /dev/nvidia-rs-modeset")
          machine.wait_until_succeeds("test \"$(readlink -f /dev/char/195:254)\" = /dev/nvidia-rs-modeset")
          # nvidia_rs_modeset registers /dev/nvidia-modeset itself
          for path in ["/dev/nvidia-rs-modeset", "/dev/nvidia-modeset"]:
              machine.wait_until_succeeds(f"test \"$({mode_and_group(path)})\" = '660 26'")
          machine.succeed("dmesg | grep -F 'nvidia_rs_drm: registered'")
    '';
  }
