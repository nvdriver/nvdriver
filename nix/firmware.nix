# Helper that packages the firmware containers nvdriver loads through the
# Linux request_firmware() API into a NixOS `hardware.firmware` package.
#
# Usage:
#
#   pkgs.nvdriver-firmware ./firmware
#
# where ./firmware mirrors the /lib/firmware layout:
#
#   nvidia-rs/<version>/<chip>.fw      pre-GSP firmware containers
#                                      (e.g. nvidia-rs/<version>/gv100.fw)
#   nvidia/<version>/gsp_<chip>.bin    GSP-RM firmware for Turing+ GPUs
#                                      (gsp_tu10x.bin / gsp_ga10x.bin, from the
#
# Without a matching container the driver still probes and reports the
# inventory as unavailable; pre-GSP bring-up (PMU/SEC2/GR) needs it.
{
  lib,
  stdenvNoCC,
}:

src:

stdenvNoCC.mkDerivation {
  name = "nvidia-rs-firmware";
  inherit src;

  dontConfigure = true;
  dontBuild = true;

  phases = [
    "unpackPhase"
    "installPhase"
    "fixupPhase"
  ];

  installPhase = ''
    runHook preInstall
    if ! test -d nvidia-rs && ! test -d nvidia; then
      echo "nvidia-rs-firmware: $src does not look like a firmware tree" >&2
      echo "(expected subdirectories nvidia-rs/ and/or nvidia/ mirroring /lib/firmware)" >&2
      exit 1
    fi
    mkdir -p $out/lib/firmware
    cp -r --no-preserve=mode,timestamps . $out/lib/firmware/
    runHook postInstall
  '';

  meta = {
    description = "Firmware containers for the nvdriver (nvidia_rs) kernel driver";
    license = lib.licenses.unfreeRedistributableFirmware; # contents are NVIDIA-signed payloads
  };
}
