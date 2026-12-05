#!/bin/sh
# Persist the development device policy for the next device creation.
set -eu

MARKER=/etc/nvdriver/dev-mode
LEGACY_RULE=/etc/udev/rules.d/62-nvdriver-dev.rules
DEVICE_DIR=/dev

status() {
    if [ -e "$MARKER" ]; then
        echo "development mode: on"
    else
        echo "development mode: off"
    fi
    if [ -e "$LEGACY_RULE" ] || [ -L "$LEGACY_RULE" ]; then
        echo "local udev override present: $LEGACY_RULE"
    fi
    for node in "$DEVICE_DIR"/nvidia-rs-rmapi-ctl "$DEVICE_DIR"/nvidia-rs-rmapi-gpu[0-9]* "$DEVICE_DIR"/nvidia-rs-uvm; do
        [ ! -e "$node" ] || ls -ld -- "$node"
    done
}

enable() {
    if [ -L "$MARKER" ] || { [ -e "$MARKER" ] && [ ! -f "$MARKER" ]; }; then
        echo "invalid development mode marker: $MARKER" >&2
        return 1
    fi
    if [ ! -e "$MARKER" ]; then
        (umask 022; mkdir -p -- "${MARKER%/*}"; touch -- "$MARKER")
    fi
}

known_legacy_rule() {
    cmp -s "$LEGACY_RULE" - <<'LEGACY' && return 0
# Development mode (tools/dev_mode.sh): root-only nvdriver nodes, so no desktop process
# keeps nvidia_rs pinned and tools/dev_reload.sh can replace the module without a reboot.
SUBSYSTEM=="misc", KERNEL=="nvidia-rs-rmapi-ctl|nvidia-rs-rmapi-gpu[0-9]*|nvidia-rs-uvm", GROUP:="root", MODE:="0600", TAG-="uaccess"
LEGACY
    cmp -s "$LEGACY_RULE" - <<'LEGACY'
# Development mode (tools/dev_mode.sh): root-only nvdriver nodes, so no desktop process
# keeps nvidia_rs (or standalone nvidia_rs_modeset / nvidia_rs_drm) pinned and
# tools/dev_reload.sh can replace the modules without a reboot.
SUBSYSTEM=="misc", KERNEL=="nvidia-rs-rmapi-ctl|nvidia-rs-rmapi-gpu[0-9]*|nvidia-rs-uvm|nvidia-rs-modeset", GROUP:="root", MODE:="0600", TAG-="uaccess"
SUBSYSTEM=="drm", KERNEL=="card[0-9]*|renderD[0-9]*", DRIVERS=="nvidia_rs", GROUP:="root", MODE:="0600", TAG-="uaccess"
LEGACY
}

migrate() {
    if [ ! -e "$LEGACY_RULE" ] && [ ! -L "$LEGACY_RULE" ]; then
        return 0
    fi
    if [ -L "$LEGACY_RULE" ] || [ ! -f "$LEGACY_RULE" ] || ! known_legacy_rule; then
        echo "preserving local udev override: $LEGACY_RULE" >&2
        return 1
    fi
    if [ "$1" != off ]; then
        enable
        echo "migrated development mode to $MARKER"
    fi
    unlink -- "$LEGACY_RULE"
}

action=${1:-status}
if [ "$#" -gt 1 ]; then
    echo "usage: $0 on|off|status|migrate" >&2
    exit 2
fi

case "$action" in
status)
    status
    ;;
on|off|migrate)
    if [ "$(id -u)" -ne 0 ]; then
        exec sudo -- sh "$(realpath -- "$0")" "$action"
    fi
    migrate "$action"
    case "$action" in
    on)
        enable
        echo "development mode on for the next device creation"
        ;;
    off)
        if [ -e "$MARKER" ] || [ -L "$MARKER" ]; then
            unlink -- "$MARKER"
        fi
        echo "development mode off for the next device creation"
        ;;
    esac
    ;;
*)
    echo "usage: $0 on|off|status|migrate" >&2
    exit 2
    ;;
esac
