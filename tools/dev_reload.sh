#!/bin/sh
# Replaces the loaded nvidia_rs with a fresh build, without a reboot.
#
#   NV_RS_DEV_RELOAD_BDF=0000:01:00.0 sh tools/dev_reload.sh [path/to/nvidia_rs.ko] [extra module parameters...]
#
# NV_RS_DEV_RELOAD_BDF is required and names the only GPU this script may unbind; it also becomes
# pci_target. Nothing else is bound or reset. Extra parameters are passed to insmod as given
# (for example dyndbg=+p, which needs CONFIG_DYNAMIC_DEBUG).
#
# Needs development mode (tools/dev_mode.sh on): any process holding a node pins the module.
# The runtime thread keeps a module reference while a GPU is bound, so the script first
# unbinds the GPU from nvidia_rs (the driver's own remove/teardown path) and then rmmods.
# Only pci_target and runtime_engines are defaulted (modprobe.d is not read); pass overrides as
# arguments, with or without a leading module path. An enabled UVM sysfs alias is carried over.
# A wedged GSP-RM makes unbind/rmmod wait forever; the script then reports it and leaves
# the stuck command behind.
# Exit 3 specifically reports failed udev settling after replacement and alias restoration.
# Exit 4 comes from tools/dev_health.sh post: the module loaded but /dev/nvidiactl or /dev/nvidia0
# does not exist (no 70-nvdriver.rules / nvdriver-devnodes.service). Bind the nodes and rerun the
# health check; no reload retry is needed.
# With nvidia_rs_drm loaded, the reload needs the file it was loaded from (or the copy a previous reload
# kept), to put it back if nvidia_rs_modeset does not unload. Without one it refuses, unless
# NV_RS_DEV_RELOAD_NO_DRM_ROLLBACK=1 accepts that such a failure can leave this host without a display.
set -u
cd "$(dirname "$0")/.." || exit 2
# Opt-in: the reload unbinds a GPU from nvidia_rs, so it must be told which single device it may touch.
# On a multi-GPU or data-center host this script never runs unless that is set deliberately.
NV_RS_DEV_RELOAD_BDF=${NV_RS_DEV_RELOAD_BDF:-}
case "$NV_RS_DEV_RELOAD_BDF" in
[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f].[0-7]) ;;
*) echo "refusing: set NV_RS_DEV_RELOAD_BDF=<lowercase domain:bus:dev.fn> (the one GPU this reload may unbind)" >&2; exit 2 ;;
esac
[ -d "/sys/bus/pci/devices/$NV_RS_DEV_RELOAD_BDF" ] || { echo "refusing: PCI device $NV_RS_DEV_RELOAD_BDF does not exist" >&2; exit 2; }
for d in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
    [ -e "$d" ] || continue
    [ "${d##*/}" = "$NV_RS_DEV_RELOAD_BDF" ] || { echo "refusing: nvidia_rs is also bound to ${d##*/}; only $NV_RS_DEV_RELOAD_BDF is allowed"; exit 2; }
done
KO=kernel-open/nvidia_rs.ko
# A leading name=value is a module parameter, not the module path.
case "${1:-}" in ""|*=*) ;; *) KO=$1; shift ;; esac
KO_DIR=$(dirname "$KO")
MODESET_KO="$KO_DIR/nvidia_rs_modeset.ko"
DRM_KO="$KO_DIR/nvidia_rs_drm.ko"
set -- "pci_target=$NV_RS_DEV_RELOAD_BDF" runtime_engines=1 "$@"
STAMP=$(date '+%Y-%m-%d %H:%M:%S')

[ -f "$KO" ] || { echo "missing $KO (make CONFIG_DEBUG_INFO_BTF_MODULES= modules)"; exit 2; }

RELOAD_MODESET=0
RELOAD_DRM=0
MODESET_ARGS=""
DRM_ARGS=""
# Copy of the last DRM module loaded here: a rebuild overwrites $DRM_KO, and the kernel refuses a DRM
# built for another nvidia_rs_modeset ABI.
DRM_SAVED=/run/nvidia-rs-dev-reload/nvidia_rs_drm.ko
DRM_RESTORE_KO=$DRM_KO

file_build_id() { readelf -n "$1" 2>/dev/null | awk '/Build ID:/ { print $3; exit }'; }
load_drm() {
    # shellcheck disable=SC2086
    sudo insmod "$1" $DRM_ARGS || return 1
    [ "$1" = "$DRM_SAVED" ] || sudo install -D -m 0644 "$1" "$DRM_SAVED" ||
        echo "cannot keep a copy of $1 for a later rollback" >&2
}

read_bool_param() {
    if [ -r "$1" ]; then
        case "$(cat "$1" 2>/dev/null)" in
            Y|y|1) echo 1 ;;
            N|n|0) echo 0 ;;
        esac
    fi
}

v=$(read_bool_param /sys/module/nvidia_rs/parameters/uvm_sysfs_compat)
[ "$v" != 1 ] || set -- uvm_sysfs_compat=1 "$@"

if [ -e /sys/module/nvidia_rs_modeset ]; then
    [ -f "$MODESET_KO" ] || { echo "missing $MODESET_KO (needed to reload loaded nvidia_rs_modeset)"; exit 2; }
    RELOAD_MODESET=1
    for p in virtual_display modeset_sysfs_compat; do
        v=$(read_bool_param "/sys/module/nvidia_rs_modeset/parameters/$p")
        [ -n "$v" ] && MODESET_ARGS="$MODESET_ARGS $p=$v"
    done
    if [ -r /sys/module/nvidia_rs_modeset/parameters/max_alloc_mb ]; then
        v=$(cat /sys/module/nvidia_rs_modeset/parameters/max_alloc_mb 2>/dev/null)
        case "$v" in ''|*[!0-9]*) ;; *) MODESET_ARGS="$MODESET_ARGS max_alloc_mb=$v" ;; esac
    fi
fi

if [ -e /sys/module/nvidia_rs_drm ]; then
    [ -f "$DRM_KO" ] || { echo "missing $DRM_KO (needed to reload loaded nvidia_rs_drm)"; exit 2; }
    RELOAD_DRM=1
    for p in modeset fbdev compat_drm_name; do
        v=$(read_bool_param "/sys/module/nvidia_rs_drm/parameters/$p")
        [ -n "$v" ] && DRM_ARGS="$DRM_ARGS $p=$v"
    done
fi

sh tools/dev_health.sh pre || { echo "health check failed: no reload attempted"; exit 1; }

if [ "$RELOAD_DRM" -ne 0 ] && [ "$RELOAD_MODESET" -ne 0 ]; then
    # The note is a 16-byte header and the 20-byte SHA-1.
    loaded_id=$(sudo cat /sys/module/nvidia_rs_drm/notes/.note.gnu.build-id 2>/dev/null | tail -c 20 | od -An -v -tx1 | tr -d ' \n')
    # Only the copy is used for the rollback: a rebuild can replace $DRM_KO at any time.
    if [ -n "$loaded_id" ] && [ "$(file_build_id "$DRM_SAVED")" != "$loaded_id" ] &&
        [ "$(file_build_id "$DRM_KO")" = "$loaded_id" ]; then
        sudo install -D -m 0644 "$DRM_KO" "$DRM_SAVED" || echo "cannot copy $DRM_KO to $DRM_SAVED" >&2
    fi
    if [ -n "$loaded_id" ] && [ "$(file_build_id "$DRM_SAVED")" = "$loaded_id" ]; then
        DRM_RESTORE_KO=$DRM_SAVED
    else
        echo "no rollback copy of the loaded nvidia_rs_drm (looked at $DRM_KO and $DRM_SAVED)." >&2
        echo "If nvidia_rs_modeset then fails to unload, the old DRM cannot be put back and the display can stay off until a reboot." >&2
        if [ "${NV_RS_DEV_RELOAD_NO_DRM_ROLLBACK:-}" != 1 ]; then
            echo "refusing: nothing was unloaded. Set NV_RS_DEV_RELOAD_NO_DRM_ROLLBACK=1 to accept that risk once." >&2
            exit 1
        fi
        echo "continuing without a rollback copy (NV_RS_DEV_RELOAD_NO_DRM_ROLLBACK=1)" >&2
    fi
fi

holders() {
    for p in /proc/[0-9]*; do
        if sudo ls -l "$p/fd" 2>/dev/null | grep -Eq 'nvidia-rs|/dev/nvidia(ctl|[0-9]|-uvm|-modeset)'; then
            echo "  ${p#/proc/} $(cat "$p/comm" 2>/dev/null)"
        fi
    done
}

rmmod_wait() {
    mod="$1"
    sudo rmmod "$mod" &
    RMMOD=$!
    i=0
    while kill -0 "$RMMOD" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 1; i=$((i + 1)); done
    if kill -0 "$RMMOD" 2>/dev/null; then
        echo "rmmod $mod has not returned after 60 s."
        sudo journalctl -k --no-pager --since "$STAMP" | tail -20
        return 124
    fi
    wait "$RMMOD" || {
        echo "rmmod $mod failed"
        sudo journalctl -k --no-pager --since "$STAMP" | tail -20
        return 1
    }
    [ -e "/sys/module/$mod" ] && { echo "$mod is still loaded"; return 1; }
    return 0
}

apply_saved_aliases() (
    mode=$1
    set -f
    # The helper only emits validated basenames; keep splitting local to this subshell.
    # shellcheck disable=SC2086
    set -- $SAVED_ALIASES
    sudo bash tools/bind_dev_nodes.sh "$mode" --only "$@"
)

stop_persistence() {
    command -v systemctl >/dev/null 2>&1 || return 0
    load_state=$(systemctl show -p LoadState --value nvidia-persistenced) || return 1
    case "$load_state" in
        loaded|masked|not-found) ;;
        *) return 1 ;;
    esac
    # Removing or masking a unit file does not stop an already active daemon.
    activity=$(systemctl show -p ActiveState --value nvidia-persistenced) || return 1
    case "$activity" in
        inactive|failed) return 0 ;;
        active) [ "$load_state" = loaded ] || return 1 ;;
        *) return 1 ;;
    esac
    # A timed-out stop job may still be running. Never race it with teardown or restart.
    if ! sudo timeout --kill-after=5s 30s systemctl stop nvidia-persistenced; then
        echo "nvidia-persistenced was active before reload. A retry cannot recover that state." >&2
        echo "Wait for the stop job to finish, then restore and verify the service before retrying." >&2
        return 1
    fi
    PERSISTED=1
}

restore_persistence() {
    [ "$PERSISTED" -ne 0 ] || return 0
    PERSISTED=0
    # A daemon start can open GPU nodes, so recheck passive host safety first.
    if ! sh tools/dev_health.sh pre; then
        echo "unsafe host during persistence restoration; not restarting nvidia-persistenced" >&2
        return 1
    fi
    # The pre-load check allows a missing core. Restoration requires a live one.
    if ! core_state=$(cat /sys/module/nvidia_rs/initstate 2>/dev/null) ||
       [ "$core_state" != live ]; then
        echo "nvidia_rs is not live; not restarting nvidia-persistenced" >&2
        return 1
    fi
    # Bound the client wait. A timed-out systemd job may still be active;
    # fail closed without probing GPU nodes or retrying the start.
    sudo timeout --kill-after=5s 30s systemctl start nvidia-persistenced 2>/dev/null
    start_rc=$?
    if [ "$start_rc" -eq 124 ] || [ "$start_rc" -eq 137 ]; then
        echo "persistence start timed out; systemd job may still be running; not probing GPU" >&2
        return 1
    fi
    if [ "$start_rc" -ne 0 ] ||
       ! systemctl is-active --quiet nvidia-persistenced 2>/dev/null; then
        echo "failed to restore nvidia-persistenced" >&2
        return 1
    fi
}

PERSISTED=0
SAVED_ALIASES=
if [ -e /sys/module/nvidia_rs ]; then
    SAVED_ALIASES=$(sudo bash tools/bind_dev_nodes.sh --list-bound) || {
        echo "cannot snapshot device aliases; no reload attempted" >&2
        exit 1
    }
    stop_persistence || {
        echo "cannot safely stop nvidia-persistenced; aborting before device teardown" >&2
        exit 1
    }
    H=$(holders)
    if [ -n "$H" ]; then
        echo "these processes hold nvidia_rs nodes; close them first:"
        echo "$H"
        # Nothing was torn down yet: put the service back.
        [ "$PERSISTED" -eq 0 ] || sudo systemctl start nvidia-persistenced 2>/dev/null
        exit 1
    fi
    # Do not take DRM down when nvidia_rs_modeset cannot follow: each module in holders/ has one reference.
    if [ "$RELOAD_DRM" -ne 0 ] && [ -r /sys/module/nvidia_rs_modeset/refcnt ]; then
        refs=$(cat /sys/module/nvidia_rs_modeset/refcnt)
        held=$(find /sys/module/nvidia_rs_modeset/holders -mindepth 1 | wc -l)
        if [ "$refs" -gt "$held" ]; then
            echo "nvidia_rs_modeset is in use ($refs references, $held from modules); nothing was unloaded" >&2
            [ "$PERSISTED" -eq 0 ] || sudo systemctl start nvidia-persistenced 2>/dev/null
            exit 1
        fi
    fi
    # The standard-path aliases keep the old inodes across a reload; drop them now and rebind after insmod.
    if ! apply_saved_aliases --unbind; then
        echo "failed to unbind /dev/nvidia* node aliases; aborting reload" >&2
        if [ -n "$SAVED_ALIASES" ]; then
            apply_saved_aliases --bind || echo "failed to restore saved aliases after unbind failure" >&2
        fi
        # No module teardown has started; restore the original service intent.
        restore_persistence || :
        exit 1
    fi
    if [ "$RELOAD_DRM" -ne 0 ]; then
        rmmod_rc=0
        rmmod_wait nvidia_rs_drm || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            # A timed-out worker may still unregister devices; do not race it.
            [ "$rmmod_rc" -ne 124 ] || exit 1
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            [ "$PERSISTED" -eq 0 ] || sudo systemctl start nvidia-persistenced 2>/dev/null
            exit 1
        fi
    fi
    if [ "$RELOAD_MODESET" -ne 0 ]; then
        rmmod_rc=0
        rmmod_wait nvidia_rs_modeset || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            [ "$rmmod_rc" -ne 124 ] || exit 1
            if [ "$RELOAD_DRM" -ne 0 ] && [ -e /sys/module/nvidia_rs_modeset ]; then
                load_drm "$DRM_RESTORE_KO" || echo "failed to restore $DRM_RESTORE_KO after nvidia_rs_modeset rmmod failure" >&2
            fi
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            [ "$PERSISTED" -eq 0 ] || sudo systemctl start nvidia-persistenced 2>/dev/null
            exit 1
        fi
    fi
    # Every PCI domain, not only 0000.
    for d in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ -e "$d" ] || continue
        echo "${d##*/}" | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind >/dev/null &
        UNBIND=$!
        i=0
        while kill -0 "$UNBIND" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 1; i=$((i + 1)); done
        if kill -0 "$UNBIND" 2>/dev/null; then
            echo "unbind of ${d##*/} has not returned after 60 s; not attempting rmmod or insmod."
            sudo journalctl -k --no-pager --since "$STAMP" | tail -20
            exit 1
        fi
        if ! wait "$UNBIND" || [ -e "$d" ]; then
            echo "unbind of ${d##*/} failed; not attempting rmmod or insmod." >&2
            sudo journalctl -k --no-pager --since "$STAMP" | tail -20
            exit 1
        fi
    done
    rmmod_wait nvidia_rs || exit 1
fi

sudo insmod "$KO" "$@" || { echo "insmod failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
# Once the replacement core is loaded, every later exit restores the original
# persistence-service intent, even if display, alias or health checks fail.
restore_persistence_on_exit() {
    reload_rc=$?
    trap - 0
    restore_persistence || { [ "$reload_rc" -ne 0 ] || reload_rc=1; }
    exit "$reload_rc"
}
trap restore_persistence_on_exit 0
if [ "$RELOAD_MODESET" -ne 0 ]; then
    # shellcheck disable=SC2086
    sudo insmod "$MODESET_KO" $MODESET_ARGS || { echo "insmod $MODESET_KO failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
fi
if [ "$RELOAD_DRM" -ne 0 ]; then
    load_drm "$DRM_KO" || { echo "insmod $DRM_KO failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
fi
UDEV_FAILED=0
if ! sudo udevadm settle; then
    echo "udev settle failed" >&2
    UDEV_FAILED=1
fi
# Restore requested aliases before reporting a settle failure.
if [ -n "$SAVED_ALIASES" ]; then
    apply_saved_aliases --bind || { echo "failed to rebind /dev/nvidia* node aliases" >&2; exit 1; }
fi
sudo journalctl -k --no-pager --since "$STAMP" -g 'nvidia_rs' | grep -v 'TRACE' | tail -40
if [ -e /dev/nvidia-modeset ]; then
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm /dev/nvidia-modeset 2>&1
else
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm 2>&1
fi
# Restore before probing; a failed/timed-out probe must not reopen GPU nodes.
restore_persistence || exit 1
trap - 0
[ "$UDEV_FAILED" -eq 0 ] || exit 3
sh tools/dev_health.sh post
