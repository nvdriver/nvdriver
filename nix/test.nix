# NixOS VM test of the module wiring. The VMs have no NVIDIA GPU: nvidia_rs loads, registers its
# control and UVM nodes and owns nothing (as in tools/vm/run_guest.py), which is enough to
# check that the stock hardware.nvidia setup plus nixosModules.default loads it under the
# stock names, with its parameters, and binds the nodes onto /dev/nvidia*. `machine` uses the
# default userspace (580.178.04) and the open-module setting (Turing and newer); `stable` uses
# nixpkgs' 620 driver, which moves nvidia_rs to the other GSP-RM boot path, and the closed-module
# setting a Volta or older host uses, under which hardware.nvidia installs `mod`, not `open`.
# `stable` also enables nvidia-container-toolkit; its CDI generator needs a GPU and fails here,
# but the script it runs shows whether /dev/char is in the spec's mounts.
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
    hardware.nvdriver.moduleParams.system_memory_pool_retain_mb = 0;
    # an early-KMS host config: the stock names must drop out of the initrd, the rest stay
    boot.initrd.kernelModules = ["nvidia" "nvidia_modeset" "nvidia-uvm" "nvidia_drm" "dm_mod"];
  };
in
  pkgs.testers.runNixOSTest {
    name = "nvdriver-nixos-module";

    nodes = {
      machine = node true {} {};
      stable = node false {userspace = "stable";} {hardware.nvidia-container-toolkit.enable = true;};
    };

    testScript = {nodes, ...}: let
      inherit (nodes.machine.hardware.nvidia.package) version;
      stableVersion = nodes.stable.hardware.nvidia.package.version;
    in ''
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
          machine.succeed("grep -x 0 /sys/module/nvidia_rs/parameters/system_memory_pool_retain_mb")

      with subtest("a 620 userspace selects gsp_abi=620 and leaves the ga10x path"):
          stable.succeed("lsmod | grep -w nvidia_rs")
          stable.succeed("grep -x '${stableVersion}' /sys/module/nvidia_rs/parameters/driver_version")
          stable.succeed("grep -x 620 /sys/module/nvidia_rs/parameters/gsp_abi")
          stable.succeed("grep -x N /sys/module/nvidia_rs/parameters/ga10x_gsp")

      with subtest("nvidia_rs nodes are bound onto the stock paths"):
          machine.wait_until_succeeds("findmnt -n -o SOURCE /dev/nvidiactl | grep -F '[/nvidia-rs-rmapi-ctl]'")
          machine.wait_until_succeeds("findmnt -n -o SOURCE /dev/nvidia-uvm | grep -F '[/nvidia-rs-uvm]'")
          machine.succeed("test -c /dev/nvidiactl -a -c /dev/nvidia-uvm")
          machine.succeed("systemctl show -p Result 'nvdriver-bind@nvidia-rs-rmapi-ctl.service' | grep -x Result=success")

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

      with subtest("the firmware nvidia_rs asks for is installed"):
          machine.succeed("test -e \"$(cat /sys/module/firmware_class/parameters/path)/nvidia/${version}/gsp_tu10x.bin\"")
          stable.succeed("test -e \"$(cat /sys/module/firmware_class/parameters/path)/nvidia/${stableVersion}/gsp_tu10x.bin\"")
          # the pre-GSP packs come from the 580.178.04 installer whatever the userspace
          for node in [machine, stable]:
              for pack in ["gv100", "gm20x", "gp100", "gp10x"]:
                  node.succeed(f"test -s \"$(cat /sys/module/firmware_class/parameters/path)/nvidia-rs/580.178.04/{pack}.fw\"")

      with subtest("the other modules are installed, not loaded, and load when named"):
          machine.succeed("modinfo -n nvidia_rs_modeset nvidia_rs_drm nvidia_rs_peermem")
          machine.fail("lsmod | grep -E '^nvidia_rs_(modeset|drm|peermem) '")
          machine.succeed("modprobe nvidia_rs_modeset && modprobe nvidia_rs_drm")
          machine.succeed("test -c /dev/nvidia-rs-modeset")
          machine.wait_until_succeeds("test \"$(readlink -f /dev/char/195:254)\" = /dev/nvidia-rs-modeset")
          machine.succeed("dmesg | grep -F 'nvidia_rs_drm: registered'")
    '';
  }
