# NixOS integration for the nvdriver (nvidia_rs.ko) clean-room Rust NVIDIA
# kernel driver.
#
# Computes-side setup (the common case):
#
#   hardware.nvidia-rs.enable = true;
#
# This builds nvidia_rs.ko (and the four companion modules plus the optional
# vendor-module bridges) against config.boot.kernelPackages, blacklists the
# vendor nvidia/nouveau kernel modules, loads nvidia_rs at boot with
# pci_target=* and runtime_engines=1, and binds the driver's /dev/nvidia-rs-*
# device nodes onto the standard /dev/nvidia* names so unmodified CUDA/NVML
# userspace (NVIDIA userspace (nvidia-smi, PyTorch), ...) works.
#
# It conflicts with `hardware.nvidia` (vendor kernel module): the
# two kernel drivers cannot own the same GPUs at the same time.
#
# Userspace (NVIDIA userspace / NVML / GLX) is NOT part of this module; combine it
# with the NVIDIA userspace packages, e.g.:
#
#   let nvidiaUserspace = config.boot.kernelPackages.nvidiaPackages.legacy_580; in {
#     hardware.nvidia-rs.enable = true;
#     hardware.nvidia-rs.persistenced = nvidiaUserspace.persistenced;
#     environment.systemPackages = [ nvidiaUserspace.package ];
#   }
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.hardware.nvidia-rs;

  # Render an attrset of module params into `options nvidia_rs key=value`
  # lines. Bools map to 1/0 like the module's own param parsing expects.
  renderParam = name: value: "options nvidia_rs ${name}=${
    if value == true then
      "1"
    else if value == false then
      "0"
    else
      toString value
  }";

  # Toolchain for the no_std Rust core: default to the one shipped by the
  # nvdriver flake overlay (pinned nightly, see docs/KERNEL_COMPAT.md for why
  # kernels with CONFIG_X86_KERNEL_IBT=y need it), else require the user to
  # pick one explicitly.
  rustc' =
    if cfg.rustc != null then
      cfg.rustc
    else if pkgs ? nvdriver-rustc then
      pkgs.nvdriver-rustc
    else
      throw ''
        hardware.nvidia-rs: no Rust toolchain for the no_std driver core.
        Either use the nvdriver flake (which provides pkgs.nvdriver-rustc,
        a pinned toolchain with x86_64-unknown-none/aarch64-unknown-none
        rust-std), or set
          hardware.nvidia-rs.rustc = <toolchain-with-bare-metal-targets>;
        e.g. from oxalica/rust-overlay:
          rust-bin.nightly."2026-11-29".minimal.override {
            targets = [ "x86_64-unknown-none" "aarch64-unknown-none" ];
          }'';

  bridgeModuleName = kind: if kind == "uvm" then "nvidia_rs_uvm_bridge" else "nvidia_rs_modeset_bridge";
in
{
  options.hardware.nvidia-rs = {
    enable = lib.mkEnableOption ''
      the nvdriver (nvidia_rs.ko) clean-room Rust NVIDIA GPU kernel driver.
      Replaces the vendor nvidia kernel module; unmodified NVIDIA
      userspace libraries keep working through the /dev/nvidia* device nodes
      this module binds'';

    package = lib.mkOption {
      type = lib.types.package;
      description = ''
        nvdriver kernel-module package (contains lib/modules and the
        nvidia-rs-bind-dev-nodes helper). Defaults to the package built from
        this repository's nix/kernel-module.nix for the configured kernel.
      '';
      defaultText = lib.literalExpression ''
        config.boot.kernelPackages.callPackage ../nix/kernel-module.nix { rustc = ...; }'';
    };

    rustc = lib.mkOption {
      type = with lib.types; nullOr package;
      default = null;
      description = ''
        Rust toolchain used to build the no_std driver core. It must ship
        rust-std for `x86_64-unknown-none` (and `aarch64-unknown-none` for
        ARM64). Defaults to `pkgs.nvdriver-rustc` from the nvdriver flake
        overlay; kernels with CONFIG_X86_KERNEL_IBT=y need a nightly toolchain
        (see docs/KERNEL_COMPAT.md).
      '';
    };

    firmware = lib.mkOption {
      type = with lib.types; nullOr package;
      default = null;
      description = ''
        Package containing the firmware containers the driver requests through
        request_firmware(): `lib/firmware/nvidia-rs/&lt;version&gt;/&lt;chip&gt;.fw`
        and optionally
        `lib/firmware/nvidia/&lt;version&gt;/gsp_*.bin` for Turing+ GSP-RM GPUs.
        Use `pkgs.nvdriver-firmware <dir>` to package such a directory.
      '';
      example = lib.literalExpression "pkgs.nvdriver-firmware ./my-firmware-tree";
    };

    moduleParams = lib.mkOption {
      type = with lib.types; attrsOf (oneOf [
        bool
        int
        str
      ]);
      default = {
        pci_target = "*";
        runtime_engines = "1";
      };
      defaultText = lib.literalExpression ''
        { pci_target = "*"; runtime_engines = "1"; }'';
      description = ''
        Module parameters for nvidia_rs, written to /etc/modprobe.d/nvidia-rs.conf.
        `pci_target` selects which GPUs the driver owns: `*` for all NVIDIA
        display-class devices, or a comma-separated BDF list such as
        `0000:01:00.0`. Empty means the driver acquires no GPUs.
      '';
      example = lib.literalExpression ''
        {
          pci_target = "0000:01:00.0";
          runtime_engines = "1";
          v100_hbm_ndiv = 82;
        }'';
    };

    loadBridges = lib.mkOption {
      type = lib.types.listOf (
        lib.types.enum [
          "uvm"
          "modeset"
        ]
      );
      default = [ ];
      description = ''
        Load vendor-module bridge modules. `uvm` (nvidia_rs_uvm_bridge.ko) lets
        the unmodified vendor nvidia-uvm.ko run against this driver;
        `modeset` (nvidia_rs_modeset_bridge.ko) exports nvidia_get_rm_ops so
        the vendor nvidia-modeset.ko / nvidia-drm.ko display stack can run on
        top. Leave empty to use the driver's built-in UVM/modeset nodes.
      '';
    };

    bindDevNodes = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Bind-mount the driver's /dev/nvidia-rs-* device nodes onto the
        standard /dev/nvidia* names (nvidiactl, nvidia-uvm, nvidia0, ...) so
        unmodified CUDA/NVML userspace works. The helper refuses to run while
        the vendor nvidia.ko is loaded.
      '';
    };

    persistenced = lib.mkOption {
      type = with lib.types; nullOr package;
      default = null;
      example = lib.literalExpression ''
        config.boot.kernelPackages.nvidiaPackages.legacy_580.persistenced'';
      description = ''
        Vendor nvidia-persistenced binary to keep driver clients alive across
        process churn. Uses the standard /dev/nvidiactl device provided by
        bindDevNodes.
      '';
    };

    blacklistedModules = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [
        "nouveau"
        "nvidia"
        "nvidia_modeset"
        "nvidia_uvm"
        "nvidia_drm"
        "nvidiafb"
        "rivafb"
        "vga16fb"
        "rivatv"
      ];
      description = ''
        Kernel modules blacklisted so nothing else claims the GPUs before
        nvidia_rs loads.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        # hardware.nvidia uses `enable` on most nixpkgs releases and `enabled`
        # (read-only, derived from videoDrivers/datacenter) on recent ones;
        # accept either, plus hardware.nvidia.datacenter.*.
        assertion =
          let
            vendorOn =
              (config.hardware.nvidia or null) != null
              && (
                let n = config.hardware.nvidia; in
                (n.enable or (n.enabled or false)) == true
                || (
                  let dc = n.datacenter or null; in
                  dc != null && ((dc.enable or (dc.enabled or false)) == true)
                )
              );
          in
          !vendorOn;
        message = "hardware.nvidia-rs conflicts with hardware.nvidia (vendor nvidia.ko): they cannot own the same GPUs. Disable one of them.";
      }
      {
        assertion = !lib.elem "nvidia" config.services.xserver.videoDrivers;
        message = "hardware.nvidia-rs: remove \"nvidia\" from services.xserver.videoDrivers; the X11/OpenCL stack that expects the vendor kernel module does not apply.";
      }
    ];

    hardware.nvidia-rs.package = lib.mkDefault (
      config.boot.kernelPackages.callPackage ../nix/kernel-module.nix { rustc = rustc'; }
    );

    boot.extraModulePackages = [ cfg.package ];

    boot.blacklistedKernelModules = cfg.blacklistedModules;

    # No MODULE_DEVICE_TABLE by design (the driver never auto-loads or competes
    boot.kernelModules = [ "nvidia_rs" ] ++ (map bridgeModuleName cfg.loadBridges);

    environment.etc."modprobe.d/nvidia-rs.conf".text =
      lib.concatStringsSep "\n" (lib.mapAttrsToList renderParam cfg.moduleParams) + "\n";

    hardware.firmware = lib.mkIf (cfg.firmware != null) [ cfg.firmware ];

    systemd.services.nvidia-rs-dev-nodes = lib.mkIf cfg.bindDevNodes {
      description = "nvdriver: bind /dev/nvidia-rs-* nodes to the standard /dev/nvidia* names";
      wantedBy = [ "multi-user.target" ];
      after = [ "systemd-modules-load.service" ];
      # Only meaningful with the driver actually loaded and owning GPUs.
      unitConfig = {
        ConditionPathExists = "/sys/module/nvidia_rs";
      };
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${cfg.package}/bin/nvidia-rs-bind-dev-nodes --bind";
        ExecStop = "${cfg.package}/bin/nvidia-rs-bind-dev-nodes --unbind";
      };
      # The bind helper needs mount/umount/mountpoint (util-linux) and
      # stat/touch (coreutils); systemd services run with a minimal PATH.
      path = with pkgs; [
        util-linux
        coreutils
      ];
    };

    systemd.services.nvidia-persistenced = lib.mkIf (cfg.persistenced != null) {
      description = "NVIDIA Persistence Daemon (nvdriver)";
      wantedBy = [ "multi-user.target" ];
      after = [ "nvidia-rs-dev-nodes.service" ];
      bindsTo = lib.mkIf cfg.bindDevNodes [ "nvidia-rs-dev-nodes.service" ];
      serviceConfig = {
        Type = "forking";
        PIDFile = "/run/nvidia-persistenced/nvidia-persistenced.pid";
        RuntimeDirectory = "nvidia-persistenced";
        ExecStart = "${cfg.persistenced}/bin/nvidia-persistenced --verbose";
        ExecStopPost = "${pkgs.coreutils}/bin/rm -rf /run/nvidia-persistenced";
      };
    };
  };
}
