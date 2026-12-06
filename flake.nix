{
  description = "nvdriver (nvidia_rs.ko): clean-room Rust kernel driver for NVIDIA GPUs, as a drop-in for NixOS's hardware.nvidia";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    self,
    nixpkgs,
    rust-overlay,
  }: let
    inherit (nixpkgs) lib;

    # aarch64 builds upstream (ARCH=arm64) but has not been tried through Nix
    systems = ["x86_64-linux"];
    forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

    # the pinned toolchain stays in rust-toolchain.toml; Nix only reads it
    toolchainFile = ./rust-toolchain.toml;
    rustChannel = (lib.importTOML toolchainFile).toolchain.channel;
    rustBin = pkgs: rust-overlay.lib.mkRustBin {} pkgs;

    # rustc for the kernel build: the pinned release plus the bare-metal core of the kernel's arch
    rustToolchainFor = kernel: let
      pkgs = nixpkgs.legacyPackages.${kernel.stdenv.buildPlatform.system};
      cpu = kernel.stdenv.hostPlatform.parsed.cpu.name;
    in
      (rustBin pkgs).stable.${rustChannel}.minimal.override {
        targets = ["${cpu}-unknown-none"];
      };

    version = let
      base = lib.removePrefix "PROJECT_VERSION := " (
        lib.head (lib.filter (lib.hasPrefix "PROJECT_VERSION") (lib.splitString "\n" (lib.readFile ./version.mk)))
      );
    in "${base}-${self.shortRev or self.dirtyShortRev or "dirty"}";

    # only what the module build reads, so docs/reports/tools churn does not rebuild it
    src = lib.fileset.toSource {
      root = ./.;
      fileset = lib.fileset.unions [
        ./Makefile
        ./utils.mk
        ./version.mk
        ./rust-toolchain.toml
        ./kernel-open
        ./src/common
        ./src/nvidia/Makefile
        ./src/nvidia/src
        ./src/nvidia/kernel
        ./tools/timer-timeout-build-product.py
        ./tools/prepare_kernel_archive.py
        ./tools/check_kernel_module.py
      ];
    };

    nvidiaPackage = import ./nix/nvidia-package.nix {
      inherit lib src version rustToolchainFor;
      extractor = ./tools/extract_gv100_firmware.py;
    };
  in {
    lib = {
      # hardware.nvidia.package = inputs.nvdriver.lib.nvidiaPackage config.boot.kernelPackages { };
      inherit nvidiaPackage;
    };

    nixosModules = {
      nvdriver = ./nix/module.nix;
      default = self.nixosModules.nvdriver;
    };

    packages = forAllSystems (
      pkgs: let
        # built against the flake's own nixpkgs kernels: CI coverage, not what a host loads
        modulesFor = kernelPackages: (nvidiaPackage kernelPackages {}).nvdriver.kmod;
      in {
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.nvdriver-modules;
        nvdriver-modules = modulesFor pkgs.linuxPackages;
        nvdriver-modules-latest = modulesFor pkgs.linuxPackages_latest;
      }
    );

    checks = forAllSystems (pkgs: {
      inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) nvdriver-modules nvdriver-modules-latest;

      nixos-module = import ./nix/test.nix {
        nvdriver = self;
        # the NVIDIA userspace is unfree
        pkgs = import nixpkgs {
          inherit (pkgs.stdenv.hostPlatform) system;
          config.allowUnfreePredicate = pkg: lib.hasPrefix "nvidia" (lib.getName pkg);
        };
      };
    });

    devShells = forAllSystems (pkgs: {
      default = pkgs.mkShell {
        packages = [
          ((rustBin pkgs).fromRustupToolchainFile toolchainFile)
          pkgs.python3
          pkgs.kmod
          pkgs.elfutils
          pkgs.pahole
        ];
        # utils.mk defaults CARGO to ~/.cargo/bin/cargo (rustup); use the shell's
        CARGO = "cargo";
        shellHook = ''
          echo "nvdriver: no /lib/modules/\$(uname -r)/build on NixOS; see docs/NIX.md, 'Developing with Nix'"
        '';
      };
    });

    formatter = forAllSystems (pkgs: pkgs.alejandra);
  };
}
