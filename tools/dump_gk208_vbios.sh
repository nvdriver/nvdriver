#!/bin/sh
# Dump the GK208M VBIOS from the PXE-booted Toshiba laptop (nouveau bound).
#
# Why: on this laptop the PCI expansion-ROM BAR yields nothing (reads EINVAL
# even when enabled via setpci 0x30 bit0), so stock NVRM-470 cannot find the
# VBIOS and first-open stalls (Model: Unknown, no /dev/nvidia*). Nouveau
# obtains the VBIOS via the ACPI _ROM path and exposes its shadow copy at
# /sys/kernel/debug/dri/0/vbios.rom — read-only, safe, no unbind needed.
#
# Prerequisites:
#   - Target booted with nouveau bound (PXE :rescue or :testnouveau entry,
#     i.e. cmdline WITHOUT module_blacklist=nouveau).
#   - PXE services up (dnsmasq + http on 10.77.0.1) and rsh working:
#     /home/kali/pxe-rescue/rsh 'echo ok'
# Usage: tools/dump_gk208_vbios.sh [output.rom]
# Default output: /home/kali/pxe-rescue/captures/gk208m-vbios.rom
set -eu

PXE=${PXE_RESCUE:-/home/kali/pxe-rescue}
OUT=${1:-$PXE/captures/gk208m-vbios.rom}
RSH=$PXE/rsh

mkdir -p "$(dirname "$OUT")"

# Preconditions (read-only checks on the target).
$RSH 'test -r /sys/kernel/debug/dri/0/vbios.rom' \
    || { echo "ERROR: nouveau debugfs vbios.rom not readable — is nouveau bound? (":rescue"/":testnouveau" boot, no module_blacklist=nouveau)" >&2; exit 1; }
$RSH 'lsmod | grep -q "^nouveau "' \
    || { echo "ERROR: nouveau is not the bound driver" >&2; exit 1; }

$RSH 'cat /sys/kernel/debug/dri/0/vbios.rom' > "$OUT"

# Verify on the host: ROM signature, PCIR vendor/device, chip string.
python3 - "$OUT" <<'PY'
import struct, sys
d = open(sys.argv[1], 'rb').read()
assert d[:2] == b'\x55\xaa', "missing ROM signature 55 AA"
ptr = struct.unpack_from('<H', d, 0x18)[0]
assert d[ptr:ptr+4] == b'PCIR', "missing PCIR signature"
vid, did = struct.unpack_from('<HH', d, ptr+4)
assert (vid, did) == (0x10de, 0x1292), f"unexpected PCIR ids {vid:#x}:{did:#x}"
assert b'GK208' in d, "GK208 chip string not found"
print(f"OK: {len(d)} bytes, PCIR 10de:1292, GK208 string present")
PY

sha256sum "$OUT"
echo "saved: $OUT"
