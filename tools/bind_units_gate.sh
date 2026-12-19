#!/bin/sh
# Exits 1 with a message where the NixOS nvdriver-bind@ units can own the /dev/nvidia* aliases, else 0.
#
#   sh tools/bind_units_gate.sh CONCLUSION [HINT...]
set -u
[ "$#" -ge 1 ] || { echo "usage: $0 CONCLUSION [HINT...]" >&2; exit 2; }
conclusion=$1
shift
# sd_booted()'s test: units run only under a running systemd
[ -d /run/systemd/system ] || exit 0
# LoadState is not-found, with status 0, only while the template is not installed
state=$(systemctl show -p LoadState --value nvdriver-bind@probe.service) || {
    echo "cannot tell whether the NixOS module's nvdriver-bind@ units are installed; $conclusion" >&2
    exit 1
}
[ "$state" != not-found ] || exit 0
echo "refusing: the NixOS module's nvdriver-bind@ units own the /dev/nvidia* aliases here; $conclusion" >&2
for hint in "$@"; do
    echo "$hint" >&2
done
exit 1
