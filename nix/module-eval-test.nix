# Smoke-test the hardware.nvidia-rs module against real nixos eval-config.
# Run with: nix eval --impure --json -f nix/module-eval-test.nix
let
  flake = builtins.getFlake (toString ./..);
  lib = (import flake.inputs.nixpkgs { }).lib;
  eval =
    extraModules:
    import (flake.inputs.nixpkgs + "/nixos/lib/eval-config.nix") {
      system = "x86_64-linux";
      modules = [
        flake.nixosModules.default
        {
          # Satisfies the filesystems.nix assertions machinery in eval-only use.
          fileSystems."/".device = "/dev/disk/by-label/nixos";
          fileSystems."/".fsType = "ext4";
        }
      ] ++ extraModules;
    };
  # Mirror how top-level.nix consumes assertions (only failed ones are forced).
  failedAssertions = sys: lib.map (x: x.message) (lib.filter (x: !x.assertion) sys.config.assertions);

  basic = eval [ { hardware.nvidia-rs.enable = true; } ];
  withBridges = eval [
    {
      hardware.nvidia-rs.enable = true;
      hardware.nvidia-rs.loadBridges = [ "uvm" ];
      hardware.nvidia-rs.moduleParams = {
        pci_target = "0000:01:00.0";
        v100_hbm_ndiv = 82;
      };
      hardware.nvidia-rs.firmware = (import flake.inputs.nixpkgs { system = "x86_64-linux"; }).runCommand "fw" { } "mkdir $out";
    }
  ];
  conflict = eval [
    {
      hardware.nvidia-rs.enable = true;
      # services.xserver.videoDrivers (hardware.nvidia.enabled is read-only);
      # on others hardware.nvidia.enable is the switch. Both must trip the
      # conflict assertions.
      services.xserver.videoDrivers = [ "nvidia" ];
      # Mirror a realistic reference-driver setup (this nixpkgs' `open` defaults
      # to null and its own assertions need an explicit choice).
      hardware.nvidia.open = false;
    }
  ];
in
{
  defaultParamsConf = basic.config.environment.etc."modprobe.d/nvidia-rs.conf".text;
  defaultKernelModules = basic.config.boot.kernelModules;
  blacklisted = basic.config.boot.blacklistedKernelModules;
  extraModulePackages = builtins.map (p: p.name) basic.config.boot.extraModulePackages;
  devNodesExecStart = basic.config.systemd.services.nvidia-rs-dev-nodes.serviceConfig.ExecStart;
  basicFailedAssertions = failedAssertions basic;
  customParamsConf = withBridges.config.environment.etc."modprobe.d/nvidia-rs.conf".text;
  bridgeKernelModules = withBridges.config.boot.kernelModules;
  # hardware.firmware's apply merges the list into a buildEnv derivation.
  firmwarePaths = builtins.map (p: p.name or "?") withBridges.config.hardware.firmware.paths;
  conflictFailedAssertions = failedAssertions conflict;
}
