# nvdriver kernel-module package (nvidia_rs.ko + companion modules).
#
# Call through a linuxPackages set so `kernel` is resolved automatically:
#
#   pkgs.linuxPackages.callPackage ./kernel-module.nix { rustc = <toolchain>; }
#
# The toolchain must provide bin/rustc plus rust-std for the bare-metal
# targets used by utils.mk (`x86_64-unknown-none`, `aarch64-unknown-none`).
# The nvdriver flake ships a pinned one (`pkgs.nvdriver-rustc`; nightly is
# required for kernels with CONFIG_X86_KERNEL_IBT=y, see docs/KERNEL_COMPAT.md).
#
# What this builds (upstream `make modules`, `make uvm-bridge`,
# `make modeset-bridge`), all installed into the NixOS module tree:
#
#   nvidia_rs.ko               core driver (built-in UVM & modeset RM nodes)
#   nvidia_rs_modeset.ko       /dev/nvidia-rs-modeset
#   nvidia_rs_drm.ko           DRM GEM/PRIME/KMS module
#   nvidia_rs_peermem.ko       GPUDirect RDMA peermem bridge
#   nvidia_rs_uvm_bridge.ko    nvUvmInterface* bridge for vendor module
#   nvidia_rs_modeset_bridge.ko nvidia_get_rm_ops bridge for vendor
#                               nvidia-modeset.ko / nvidia-drm.ko
#
# The vendor-module conformance checks (check_uvm_/check_modeset_symbol_
# conformance.py) are skipped here: they read the host's vendor kernel
# module files via `modinfo`, which a build sandbox cannot see. Run them from the
# repo checkout on a host that has the vendor modules installed.
{
  lib,
  stdenv,
  kernel,
  rustc,
  binutils,
  kmod,
  python3,
}:

let
  versionMk = builtins.readFile ../version.mk;
  version =
    let
      m = lib.strings.match "[^\n]*PROJECT_VERSION := ([^\n]+)[^\n]*" versionMk;
    in
    if m == null then "0.1.0" else builtins.elemAt m 0;

  # Keep the build closure to exactly what `make modules` needs.
  src = lib.cleanSourceWith {
    src = ../.;
    name = "nvdriver-source";
    filter =
      path: _type:
      let
        rel = lib.strings.removePrefix (toString ../. + "/") (toString path);
      in
      builtins.elem rel [
        "Makefile"
        "utils.mk"
        "version.mk"
        "rust-toolchain.toml"
        # Directory entries must be kept so the prefix rules below can
        # traverse into them.
        "src"
        "kernel-open"
        "tools"
      ]
      || lib.any (d: lib.hasPrefix "${d}/" rel) [
        "src"
        "kernel-open"
        "tools"
      ];
  };

  # The Rust core compiles for the bare-metal targets in utils.mk.
  rustStdTargets = [
    "x86_64-unknown-none"
    "aarch64-unknown-none"
  ];
in

stdenv.mkDerivation (finalAttrs: {
  pname = "nvidia-rs";
  inherit version src;

  hardeningDisable = [ "all" ];
  nativeBuildInputs = [
    rustc
    binutils
    kmod
    python3
  ];

  # utils.mk and check_kernel_module.py read these from the environment, so
  # export them instead of passing makeFlags (the IBT detection grep and the
  # kernel-hygiene gate must both see the same kernel .config).
  env = {
    KERNEL_UNAME = kernel.modDirVersion;
    KERNEL_SOURCES = "${kernel.dev}/lib/modules/${kernel.modDirVersion}/build";
    KERNEL_OUTPUT = "${kernel.dev}/lib/modules/${kernel.modDirVersion}/build";
    RUSTC = "${rustc}/bin/rustc";
  };

  preBuild = ''
    # tools/check_kernel_module.py writes its report under reports/ (which the
    # filtered build source does not carry); the build log keeps the summary.
    mkdir -p reports
    for tgt in ${lib.concatStringsSep " " rustStdTargets}; do
      if ! test -e "${rustc}/lib/rustlib/$tgt/lib"; then
        echo "ERROR: rust toolchain at ${rustc} has no rust-std for $tgt." >&2
        echo "       nvdriver builds its no_std Rust core against bare-metal" >&2
        echo "       targets; provide a toolchain with those targets, e.g." >&2
        echo "       oxalica/rust-overlay rust-bin.nightly.\"2026-11-29\".minimal" >&2
        echo "       with targets = [ \"x86_64-unknown-none\" \"aarch64-unknown-none\" ]" >&2
        exit 1
      fi
    done
  '';

  buildPhase = ''
    runHook preBuild
    # `modules` builds the Rust core (src/nvidia) + the four modules in
    # kernel-open and runs the offline kernel-hygiene gate
    # (tools/check_kernel_module.py).
    make modules
    # Bridges link against kernel-open/Module.symvers and must come after.
    # BRIDGE_CONFORMANCE=0: reference .ko conformance needs the host's reference
    # modules and cannot run in this sandbox.
    make uvm-bridge modeset-bridge BRIDGE_CONFORMANCE=0
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    # Upstream requires staging (never installs straight to /); $out is the
    # staging area. Bridges are not covered by modules_install, so install
    # them next to the other modules afterwards.
    make modules_install INSTALL_MOD_PATH=$out
    install -Dm644 -t $out/lib/modules/${kernel.modDirVersion}/updates \
      kernel-open/uvm_bridge/nvidia_rs_uvm_bridge.ko \
      kernel-open/modeset_bridge/nvidia_rs_modeset_bridge.ko
    # Dev-node bind helper (mounts nvidia_rs misc devices onto the standard
    # /dev/nvidia* names so unmodified CUDA/NVML userspace works).
    install -Dm755 tools/bind_dev_nodes.sh $out/bin/nvidia-rs-bind-dev-nodes
    runHook postInstall
  '';

  passthru = {
    inherit kernel rustc;
    moduleNames = [
      "nvidia_rs"
      "nvidia_rs_modeset"
      "nvidia_rs_drm"
      "nvidia_rs_peermem"
      "nvidia_rs_uvm_bridge"
      "nvidia_rs_modeset_bridge"
    ];
  };

  meta = {
    description = "Clean-room no_std Rust NVIDIA GPU kernel driver (nvidia_rs.ko)";
    longDescription = ''
      nvdriver is a drop-in open-source replacement for the NVIDIA
      kernel driver: unmodified libcuda.so / libnvidia-ml.so / nvidia-smi /
      PyTorch / llama.cpp userspace runs on top of it, with pre-GSP
      (Maxwell, Pascal, Volta/GV100) and GSP-RM (Turing through Rubin)
      architectures supported, plus vendor nvidia-uvm.ko / nvidia-modeset.ko /
      nvidia-drm.ko interop via the bridge modules.

      The module binds GPUs only when the `pci_target` module parameter names
      them (e.g. `pci_target=*`); the NixOS module (hardware.nvidia-rs)
      configures and loads it.
    '';
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
    mainProgram = "nvidia-rs-bind-dev-nodes";
  };
})
