# Import once; inert until hardware.nvidia.package is an nvdriver package (lib.nvidiaPackage).
# NixOS's hardware.nvidia module still does the work (userspace, firmware, GL/Vulkan ICDs,
# nvidia-smi); this adds what differs for nvidia_rs:
#  - stock module names (nvidia, nvidia_uvm, nvidia_modeset, nvidia_drm) resolve to nvidia_rs,
#    which never autoloads. Like install.sh, only nvidia_rs is loaded: nvidia_rs_modeset and
#    nvidia_rs_drm are installed, but load only when asked for by name
#  - those stock names dropped from the initrd module lists, where nothing provides them
#  - nvidia_rs parameters: GPUs to own, GSP-RM boot path and ABI, reported driver version
#  - /dev/nvidia-rs-* bind-mounted onto the /dev/nvidia* paths libcuda and NVML open
#  - install.sh's /dev/char/195:* links (#178), and with nvidia-container-toolkit a read-only
#    /dev/char in the CDI spec (#159): NVML resolves the misc-major nodes through /dev/char. The
#    host's links name the raw nvidia-rs-* nodes, which a container does not get, so the
#    container's /dev/char is /run/nvdriver/char, whose links name the stock paths the spec lists
#  - the GV100/Maxwell/Pascal firmware packs install.sh extracts from the 580.178.04 installer
# /sys/module/{nvidia,nvidia_uvm}/initstate is not staged, unlike tools/rmapi_namespace_launcher.py
# (docs/NIX.md, "No /sys/module/nvidia"): the check on it that blocks NVML (#133, #410) is in the
# setuid /usr/bin/nvidia-modprobe, which NixOS does not install.
{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.hardware.nvidia;
  nv = cfg.package.nvdriver or null;
  active = cfg.enabled && nv != null;

  bindNode = pkgs.writeShellApplication {
    name = "nvdriver-bind-node";
    runtimeInputs = [pkgs.coreutils pkgs.util-linux];
    text = ''
      node=$1
      case "$node" in
        nvidia-rs-rmapi-ctl)
          dst=/dev/nvidiactl
          char=195:255
          ;;
        nvidia-rs-uvm)
          dst=/dev/nvidia-uvm
          char=504:0
          ;;
        nvidia-rs-rmapi-gpu[0-9]*)
          dst=/dev/nvidia''${node#nvidia-rs-rmapi-gpu}
          char=195:''${node#nvidia-rs-rmapi-gpu}
          ;;
        *)
          echo "nvdriver-bind-node: not an nvdriver node: $node" >&2
          exit 2
          ;;
      esac
      src=/dev/$node
      [ -c "$src" ] || exit 0
      # the container's /dev/char (CDI mount below): absolute links to the stock path, which the
      # CDI spec injects, where the host's udev links name $src, which it does not
      mkdir -p /run/nvdriver/char
      ln -sfn "$dst" "/run/nvdriver/char/$char"
      want=$(stat -Lc '%t:%T' "$src")
      if mountpoint -q "$dst"; then
        [ "$(stat -Lc '%t:%T' "$dst")" = "$want" ] && exit 0
        umount "$dst"
      fi
      [ -e "$dst" ] || touch "$dst"
      mount --bind "$src" "$dst"
    '';
  };

  # the modules nixpkgs' NVIDIA open/mod packages ship and nvdriver's replace; modprobe treats
  # - and _ alike, so both spellings
  stockModules = lib.unique (lib.concatMap (m: [m (lib.replaceStrings ["_"] ["-"] m)]) [
    "nvidia"
    "nvidia_uvm"
    "nvidia_modeset"
    "nvidia_drm"
    "nvidia_peermem"
  ]);

  renderValue = v:
    if lib.isBool v
    then
      (
        if v
        then "1"
        else "0"
      )
    else toString v;
in {
  options.hardware.nvdriver.moduleParams = lib.mkOption {
    type = lib.types.attrsOf (lib.types.oneOf [lib.types.bool lib.types.int lib.types.str]);
    default = {};
    example = {
      pci_target = "0000:01:00.0";
      v100_hbm_ndiv = 0;
    };
    description = ''
      Parameters for nvidia_rs (README, "Install & Useful Module Options"), on top of the defaults
      set when hardware.nvidia.package is an nvdriver package: pci_target = "*",
      runtime_engines = 1, and gsp_abi / ga10x_gsp / driver_version matching the userspace. The stock
      hardware.nvidia.moduleParams only accepts NVIDIA's module names, and modprobe applies
      `options nvidia ...` only when the module is loaded under that alias, so these go here.
    '';
  };

  config = lib.mkIf active {
    hardware.nvdriver.moduleParams = lib.mapAttrs (_: lib.mkDefault) {
      # every NVIDIA display-class device; a BDF list ("0000:01:00.0,...") leaves the rest alone
      pci_target = "*";
      # boot the engines at first open and keep them for RM API / UVM clients (README Quick Start)
      runtime_engines = true;
      gsp_abi = nv.gspAbi;
      # the GSP-RM boot path on Turing..Blackwell: ga10x*.rs (580.178.04 only) or gsp_bringup's
      ga10x_gsp = nv.ga10xGsp;
      driver_version = nv.driverVersion;
    };

    boot = {
      # nvidia_rs has no PCI aliases, so nothing would load it on its own
      kernelModules = ["nvidia_rs"];
      extraModprobeConfig = lib.concatStringsSep "\n" [
        "alias nvidia nvidia_rs"
        # UVM is built into nvidia_rs (/dev/nvidia-rs-uvm)
        "alias nvidia_uvm nvidia_rs"
        # the stock module loads these with services.xserver.enable; keep them to nvidia_rs, as
        # install.sh blocks them, rather than loading nvidia_rs_modeset / nvidia_rs_drm
        "alias nvidia_modeset nvidia_rs"
        "alias nvidia_drm nvidia_rs"
        "options nvidia_rs ${lib.concatStringsSep " " (lib.mapAttrsToList (k: v: "${k}=${renderValue v}") config.hardware.nvdriver.moduleParams)}"
      ];
      # Stock names an early-KMS setup lists for the initrd (or a specialisation inherits from the
      # stock host config) have no .ko here, and the initrd's module closure is resolved without
      # the aliases above, so it would fail to build. nvidia_rs loads in stage 2 instead.
      initrd = let
        off = lib.genAttrs stockModules (_: lib.mkForce false);
      in {
        kernelModules = off;
        availableKernelModules = off;
      };
    };

    # nvidia-rs/580.178.04/*.fw, next to the stock GSP firmware hardware.nvidia installs
    hardware.firmware = [nv.firmware];

    services.udev.extraRules = ''
      ACTION=="add", SUBSYSTEM=="misc", KERNEL=="nvidia-rs-rmapi-ctl|nvidia-rs-rmapi-gpu[0-9]*|nvidia-rs-uvm", TAG+="systemd", ENV{SYSTEMD_WANTS}+="nvdriver-bind@%k.service"
      # the char-major-195 names NVML looks the nodes up by (install.sh, #178)
      SUBSYSTEM=="misc", KERNEL=="nvidia-rs-rmapi-ctl", SYMLINK+="char/195:255"
      SUBSYSTEM=="misc", KERNEL=="nvidia-rs-rmapi-gpu[0-9]*", SYMLINK+="char/195:%n"
      SUBSYSTEM=="misc", KERNEL=="nvidia-rs-modeset", SYMLINK+="char/195:254"
      SUBSYSTEM=="misc", KERNEL=="nvidia-rs-uvm", SYMLINK+="char/504:0"
    '';

    # NVML in a container resolves the nodes through /dev/char, which a container's own /dev lacks
    # (#159). The host's /dev/char links are relative to the raw nvidia-rs-* nodes, which the spec
    # does not list, so they would dangle; nvdriver-bind-node keeps links to the stock paths in
    # /run/nvdriver/char, and that is what containers get
    systemd.tmpfiles.rules = lib.mkIf config.hardware.nvidia-container-toolkit.enable [
      "d /run/nvdriver/char 0755 root root -"
    ];
    hardware.nvidia-container-toolkit.mounts = lib.mkIf config.hardware.nvidia-container-toolkit.enable [
      {
        hostPath = "/run/nvdriver/char";
        containerPath = "/dev/char";
        mountOptions = ["ro" "nosuid" "rbind"];
      }
    ];

    # one instance per node, so a GPU node that appears while another is being bound is not missed
    systemd.services."nvdriver-bind@" = {
      description = "Bind /dev/%i onto its NVIDIA device path";
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${lib.getExe bindNode} %i";
        # the toolkit regenerates its CDI spec on the `nvidia` module's udev event, which nvidia_rs
        # never sends; do it once the node it will list is in place
        ExecStartPost =
          lib.mkIf config.hardware.nvidia-container-toolkit.enable
          "${lib.getExe' config.systemd.package "systemctl"} --no-block restart nvidia-container-toolkit-cdi-generator.service";
      };
    };
  };
}
