#!/bin/sh
# Development mode for nvidia_rs: device nodes root-only, so the module can be reloaded.
#
#   sh tools/dev_mode.sh on       install the rule; takes effect when the nodes are next created
#   sh tools/dev_mode.sh off      remove it and give the nodes back to the seat user
#   sh tools/dev_mode.sh status
set -eu
cd "$(dirname "$0")/.."
RULE=/etc/udev/rules.d/62-nvdriver-dev.rules
SRC_RULE=packaging/arch/62-nvdriver-dev.rules

if [ "$#" -gt 1 ]; then
    echo "usage: $0 on|off|status" >&2
    exit 2
fi

# Re-run udev on existing nvdriver nodes so a changed rule takes effect
# without reloading the module. The dev rule's MODE:="0600" only applies to
# nodes (re)processed after it was installed or updated.
reprocess_nodes() {
    for n in /sys/class/misc/nvidia-rs-rmapi-ctl /sys/class/misc/nvidia-rs-rmapi-gpu[0-9]* \
        /sys/class/misc/nvidia-rs-uvm /sys/class/misc/nvidia-rs-modeset \
        /sys/class/nvidia-rs-compat/nvidia-rs-uvm; do
        [ -e "$n" ] || continue
        sudo udevadm trigger --action=add "$n"
    done
    for n in /sys/class/drm/card[0-9]* /sys/class/drm/renderD[0-9]*; do
        case "${n##*/}" in *-*) continue ;; esac
        [ -e "$n" ] || continue
        m=$(readlink "$n/device/driver/module" 2>/dev/null || true)
        case "$m" in
            */module/nvidia_rs) sudo udevadm trigger --action=add "$n" ;;
        esac
    done
    sudo udevadm settle
}

case "${1:-status}" in
on)
    [ -f "$SRC_RULE" ] || { echo "missing udev rule: $SRC_RULE" >&2; exit 1; }
    sudo install -m 644 "$SRC_RULE" "$RULE"
    sudo udevadm control --reload
    reprocess_nodes
    echo "development mode on (existing and newly created nodes are root-only)"
    ;;
off)
    sudo rm -f "$RULE"
    sudo udevadm control --reload
    reprocess_nodes
    echo "development mode off"
    ;;
status)
    if [ ! -e "$RULE" ]; then
        echo "development mode: off"
    elif cmp -s "$SRC_RULE" "$RULE"; then
        echo "development mode: on"
    else
        echo "development mode: the installed rule is not this tree's; run: sh tools/dev_mode.sh on"
    fi
    ls -l /dev/nvidia-rs-rmapi-ctl /dev/nvidia-rs-rmapi-gpu[0-9]* /dev/nvidia-rs-uvm 2>/dev/null || true
    ;;
*)
    echo "usage: $0 on|off|status" >&2
    exit 2
    ;;
esac
