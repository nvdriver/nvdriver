{
  description = ''
    nvdriver — clean-room no_std Rust NVIDIA GPU kernel driver (nvidia_rs.ko)
    for Maxwell through Rubin, with NixOS integration (hardware.nvidia-rs).
  '';

  inputs = {
    # Pinned to the nixpkgs revision this integration was verified against.
    # Override freely: any reasonably recent (>= 25.05) nixpkgs works.
    nixpkgs.url = "github:NixOS/nixpkgs/94c3211b0ee8ba969a3f12eb4aff8ba0f72971dd";

    # Binary-distributed Rust toolchains with the bare-metal rust-std targets
    # the no_std driver core needs (x86_64-unknown-none / aarch64-unknown-none).
    rust-overlay = {
      url = "github:oxalica/rust-overlay/b444040d9bdb292abbd223922d24d57f7ee8b7cd";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      lib = nixpkgs.lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f system);

      makePkgs =
        system: overlays:
        import nixpkgs {
          inherit system overlays;
        };
    in
    {
      # Defined in nix/overlay.nix so non-flake configuration.nix users can
      # import the same overlay.
      overlays.default = import ./nix/overlay.nix;

      packages = forAllSystems (
        system:
        let
          pkgs = makePkgs system [
            rust-overlay.overlays.default
            self.overlays.default
          ];
        in
        {
          # Kernel module package built for this nixpkgs' default linuxPackages.
          # For another kernel (e.g. linuxPackages_6_12):
          #   pkgs.linuxPackages_6_12.callPackage ./nix/kernel-module.nix { rustc = pkgs.nvdriver-rustc; }
          nvidia-rs = pkgs.linuxPackages.callPackage ./nix/kernel-module.nix {
            rustc = pkgs.nvdriver-rustc;
          };
          default = self.packages.${system}.nvidia-rs;
        }
      );

      nixosModules = {
        # Self-contained: injects the rust-overlay (for the pinned toolchain)
        # plus the nvdriver overlay — both purely additive — so the module
        # works with no user-side overlay wiring.
        nvidia-rs = {
          imports = [ ./nix/nixos-module.nix ];
          nixpkgs.overlays = [
            rust-overlay.overlays.default
            self.overlays.default
          ];
        };
        default = self.nixosModules.nvidia-rs;
      };

      # Convenience: a ready-to-evaluate NixOS configuration module list entry.
      # Usage:  imports = [ nvdriver.nixosModules.default ];
      #         hardware.nvidia-rs.enable = true;
    };
}
