# nvdriver overlay: pinned Rust toolchains (with the no_std bare-metal
# targets the driver core builds against) and the firmware helper.
#
# Purely additive — it only defines new `nvdriver-*` attributes and never
# overrides existing packages.
#
# Use together with oxalica/rust-overlay, which provides `final.rust-bin`
# (the nvdriver flake applies it automatically when you use
# nvdriver.nixosModules.default):
#
#   nixpkgs.overlays = [
#     (import (builtins.fetchGit {
#       url = "https://github.com/oxalica/rust-overlay";
#       rev = "b444040d9bdb292abbd223922d24d57f7ee8b7cd";
#     }))
#     (import /path/to/nvdriver/nix/overlay.nix)
#   ];
final: _prev:
let
  # The no_std Rust core targets utils.mk builds for.
  rustTargets = [
    "x86_64-unknown-none"
    "aarch64-unknown-none"
  ];
in
{
  # Nightly toolchain: required for kernels with CONFIG_X86_KERNEL_IBT=y
  # (NixOS' default x86_64 kernel enables it); utils.mk adds
  # -Z cf-protection=branch based on the kernel .config. See
  # docs/KERNEL_COMPAT.md.
  nvdriver-rustc =
    let rb = final.rust-bin or null;
    in
    if rb == null then
      throw ''
        nvdriver-rustc needs the oxalica/rust-overlay in nixpkgs.overlays
        (the nvdriver flake applies it itself when you use
        nvdriver.nixosModules.default). Alternatively set
        hardware.nvidia-rs.rustc to a toolchain that ships rust-std for
        x86_64-unknown-none / aarch64-unknown-none.''
    else
      rb.nightly."2026-11-29".minimal.override {
        targets = rustTargets;
      };
  # Stable fallback for non-IBT kernels (matches rust-toolchain.toml).
  nvdriver-rustc-stable =
    let rb = final.rust-bin or null;
    in
    if rb == null then
      throw "nvdriver-rustc-stable needs the oxalica/rust-overlay in nixpkgs.overlays"
    else
      rb.stable."1.100.0".minimal.override {
        targets = rustTargets;
      };
  # pkgs.nvdriver-firmware <dir> — package request_firmware() containers
  # (nvidia-rs/<version>/<chip>.fw, nvidia/<version>/gsp_*.bin) for
  # hardware.nvidia-rs.firmware.
  nvdriver-firmware = final.callPackage ./firmware.nix { };
}
