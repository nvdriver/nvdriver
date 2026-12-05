#!/bin/sh
# Replaces the loaded nvidia_rs with a fresh build, without a reboot.
#
#   NV_RS_DEV_RELOAD_BDF=0000:01:00.0 sh tools/dev_reload.sh [--check] [path/to/nvidia_rs.ko] [extra module parameters...]
#   NV_RS_DEV_RELOAD_BDF=0000:01:00.0 sh tools/dev_reload.sh [--check] --unload-only
#
# NV_RS_DEV_RELOAD_BDF is required and names the only GPU this script may unbind; it also becomes
# pci_target. Nothing else is bound or reset. Extra parameters are passed to insmod as given
# (for example dyndbg=+p, which needs CONFIG_DYNAMIC_DEBUG).
#
# Needs development mode (tools/dev_mode.sh on): any process holding a node pins the module.
# For Ada, obtain firmware shutdown and DMA retirement confirmation before PCI unbind.
# runtime_engines defaults to 1 (modprobe.d is not read); pci_target is fixed
# to the selected BDF.
set -u
cd "$(dirname "$0")/.." || exit 2
# Opt-in: the reload unbinds a GPU from nvidia_rs, so it must be told which single device it may touch.
# On a multi-GPU or data-center host this script never runs unless that is set deliberately.
NV_RS_DEV_RELOAD_BDF=${NV_RS_DEV_RELOAD_BDF:-}
if ! printf '%s\n' "$NV_RS_DEV_RELOAD_BDF" | grep -qxE '[0-9a-f]{4,8}:[0-9a-f]{2}:[01][0-9a-f]\.[0-7]'; then
    echo "refusing: set NV_RS_DEV_RELOAD_BDF=<domain:bus:dev.fn> (the one GPU this reload may unbind)"
    exit 2
fi
[ -d "/sys/bus/pci/devices/$NV_RS_DEV_RELOAD_BDF" ] || { echo "refusing: PCI device $NV_RS_DEV_RELOAD_BDF does not exist" >&2; exit 2; }
DRIVER=/sys/bus/pci/drivers/nvidia_rs
for d in "$DRIVER"/*:*:*.*; do
    [ -e "$d" ] || continue
    [ "${d##*/}" = "$NV_RS_DEV_RELOAD_BDF" ] || { echo "refusing: nvidia_rs is also bound to ${d##*/}; only $NV_RS_DEV_RELOAD_BDF is allowed"; exit 2; }
done
KO=kernel-open/nvidia_rs.ko
CHECK_ONLY=0
if [ "${1:-}" = "--check" ]; then
    CHECK_ONLY=1
    shift
fi
UNLOAD_ONLY=0
if [ "${1:-}" = "--unload-only" ]; then
    [ "$#" -eq 1 ] || { echo "--unload-only takes no other arguments" >&2; exit 2; }
    UNLOAD_ONLY=1
    shift
fi
# A leading name=value is a module parameter, not the module path.
case "${1:-}" in ""|*=*) ;; *) KO=$1; shift ;; esac
for arg do
    case "$arg" in
        pci_target=*|pci-target=*) echo "refusing: pci_target is set by NV_RS_DEV_RELOAD_BDF"; exit 2 ;;
    esac
done
set -- "pci_target=$NV_RS_DEV_RELOAD_BDF" runtime_engines=1 "$@"
STAMP=$(date '+%Y-%m-%d %H:%M:%S')

if [ "$UNLOAD_ONLY" -eq 0 ]; then
    [ -f "$KO" ] || { echo "missing $KO (make CONFIG_DEBUG_INFO_BTF_MODULES= modules)"; exit 2; }
    if [ "$(modinfo -F name "$KO")" != nvidia_rs ] ||
       ! vermagic=$(modinfo -F vermagic "$KO") ||
       [ "${vermagic%% *}" != "$(uname -r)" ]; then
        echo "refusing: $KO is not an nvidia_rs module for the running kernel"
        exit 2
    fi
fi
KO_DIR=$(dirname "$KO")
MODESET_KO="$KO_DIR/nvidia_rs_modeset.ko"
DRM_KO="$KO_DIR/nvidia_rs_drm.ko"
RELOAD_MODESET=0
RELOAD_DRM=0
MODESET_ARGS=""
DRM_ARGS=""

read_bool_param() {
    if [ -r "$1" ]; then
        case "$(cat "$1" 2>/dev/null)" in
            Y|y|1) echo 1 ;;
            N|n|0) echo 0 ;;
        esac
    fi
}

if [ -e /sys/module/nvidia_rs_modeset ]; then
    [ "$UNLOAD_ONLY" -ne 0 ] || [ -f "$MODESET_KO" ] || { echo "missing $MODESET_KO (needed to reload loaded nvidia_rs_modeset)"; exit 2; }
    RELOAD_MODESET=1
    v=$(read_bool_param /sys/module/nvidia_rs_modeset/parameters/virtual_display)
    [ -n "$v" ] && MODESET_ARGS="$MODESET_ARGS virtual_display=$v"
    if [ -r /sys/module/nvidia_rs_modeset/parameters/max_alloc_mb ]; then
        v=$(cat /sys/module/nvidia_rs_modeset/parameters/max_alloc_mb 2>/dev/null)
        case "$v" in ''|*[!0-9]*) ;; *) MODESET_ARGS="$MODESET_ARGS max_alloc_mb=$v" ;; esac
    fi
fi

if [ -e /sys/module/nvidia_rs_drm ]; then
    [ "$UNLOAD_ONLY" -ne 0 ] || [ -f "$DRM_KO" ] || { echo "missing $DRM_KO (needed to reload loaded nvidia_rs_drm)"; exit 2; }
    RELOAD_DRM=1
    for p in modeset fbdev compat_drm_name; do
        v=$(read_bool_param "/sys/module/nvidia_rs_drm/parameters/$p")
        [ -n "$v" ] && DRM_ARGS="$DRM_ARGS $p=$v"
    done
fi

sh tools/dev_health.sh pre || { echo "health check failed: no reload attempted"; exit 1; }

holders() {
    sudo -n true || { echo "cannot inspect NVIDIA device holders without passwordless sudo" >&2; return 1; }
    for p in /proc/[0-9]*; do
        [ -d "$p" ] || continue
        listing=$(sudo -n ls -l "$p/fd" 2>/dev/null) || {
            [ -d "$p" ] || continue
            printf 'cannot inspect device holders for live process %s\n' "${p#/proc/}" >&2
            return 1
        }
        devices=$(printf '%s\n' "$listing" |
            sed -n 's/^.* -> //p' |
            grep -E 'nvidia-rs|/dev/nvidia(ctl|[0-9]|-uvm|-modeset)')
        [ -n "$devices" ] || continue
        printf '  %s %s\n%s\n' "${p#/proc/}" "$(cat "$p/comm" 2>/dev/null)" "$devices"
    done
}

REBIND=0
module_step() {
    action=$1; shift
    sudo -n timeout -k 5 60 "$@"
    result=$?
    [ "$result" -eq 0 ] && return 0
    echo "$action failed (exit $result); stopping the reload." >&2
    sudo -n journalctl -k --no-pager --since "$STAMP" | tail -20
    return "$result"
}

restore_before_prepare() {
    if [ "$RELOAD_MODESET" -ne 0 ] && [ ! -e /sys/module/nvidia_rs_modeset ]; then
        # shellcheck disable=SC2086
        module_step "restore $MODESET_KO" insmod "$MODESET_KO" $MODESET_ARGS || return "$?"
    fi
    if [ "$RELOAD_DRM" -ne 0 ] && [ ! -e /sys/module/nvidia_rs_drm ]; then
        # shellcheck disable=SC2086
        module_step "restore $DRM_KO" insmod "$DRM_KO" $DRM_ARGS || return "$?"
    fi
    if [ "$PERSISTED" -ne 0 ]; then
        sudo -n timeout -k 5 30 systemctl start nvidia-persistenced || return "$?"
    fi
}

LOADED=0
if [ -e /sys/module/nvidia_rs ]; then
    LOADED=1
    prepare=
    if [ -e "$DRIVER/$NV_RS_DEV_RELOAD_BDF" ]; then
        ada_param=/sys/module/nvidia_rs/parameters/experimental_r620_ada
        ada=N
        if [ -e "$ada_param" ]; then
            ada=$(sudo -n cat "$ada_param") || exit "$?"
        fi
        device_id=$(cat "$DRIVER/$NV_RS_DEV_RELOAD_BDF/device") || exit "$?"
        attribute="$DRIVER/$NV_RS_DEV_RELOAD_BDF/prepare_reload"
        # Unified-runtime Ada does not expose the old experimental module parameter.
        case "$device_id" in 0x26??|0x27??|0x28??) ada=Y ;; esac
        if [ "$ada" = Y ] || [ -e "$attribute" ]; then
            if [ ! -e "$attribute" ]; then
                echo "refusing to unbind Ada: the loaded driver has no firmware shutdown gate" >&2
                exit 1
            fi
            prepare=$attribute
        fi
    fi
    if [ "$CHECK_ONLY" -eq 1 ]; then
        H=$(holders) || exit "$?"
        if [ -n "$H" ]; then
            printf 'Processes with NVIDIA device nodes open:\n%s\n' "$H"
            exit 1
        fi
    fi
fi

if [ "$CHECK_ONLY" -eq 1 ]; then
    if [ "$UNLOAD_ONLY" -eq 0 ]; then
        printf 'Candidate %s matches kernel release %s.\n' "$KO" "${vermagic%% *}"
    fi
    printf 'Reload preflight passed for %s.\n' "$NV_RS_DEV_RELOAD_BDF"
    exit 0
fi

if [ "$LOADED" -eq 1 ]; then
    if [ -e "$DRIVER/$NV_RS_DEV_RELOAD_BDF" ]; then
        sh tools/dev_health.sh pre-unbind "$NV_RS_DEV_RELOAD_BDF" || exit "$?"
    fi
    PERSISTED=0
    systemctl is-active --quiet nvidia-persistenced 2>/dev/null && PERSISTED=1
    service_state=$(systemctl show -p LoadState --value nvidia-persistenced) || exit "$?"
    if [ "$service_state" != not-found ]; then
        sudo -n timeout -k 5 30 systemctl stop nvidia-persistenced || exit "$?"
    fi
    if ! H=$(holders); then
        [ "$PERSISTED" -eq 0 ] || sudo -n systemctl start nvidia-persistenced
        exit 1
    elif [ -n "$H" ]; then
        echo "these processes hold nvidia_rs nodes; close them first:"
        echo "$H"
        # Nothing was torn down yet: put the service back.
        [ "$PERSISTED" -eq 0 ] || sudo systemctl start nvidia-persistenced 2>/dev/null
        exit 1
    fi
    # Display modules must release their GPU state before the firmware shutdown gate.
    if [ "$RELOAD_DRM" -ne 0 ]; then
        module_step 'rmmod nvidia_rs_drm' rmmod nvidia_rs_drm || {
            result=$?
            if [ "$result" -ne 124 ] && [ "$result" -ne 137 ]; then
                restore_before_prepare
            fi
            exit "$result"
        }
    fi
    if [ "$RELOAD_MODESET" -ne 0 ]; then
        module_step 'rmmod nvidia_rs_modeset' rmmod nvidia_rs_modeset || {
            modeset_error=$?
            if [ "$modeset_error" -ne 124 ] && [ "$modeset_error" -ne 137 ]; then
                restore_before_prepare
            fi
            exit "$modeset_error"
        }
    fi
    if [ -e "$DRIVER/$NV_RS_DEV_RELOAD_BDF" ]; then
        if [ -n "$prepare" ]; then
            # shellcheck disable=SC2016
            module_step "prepare Ada reload" sh -c 'printf "1\n" > "$1"' sh "$prepare" || {
                result=$?
                if [ "$result" -ne 124 ] && [ "$result" -ne 137 ] &&
                   [ "$(cat "${prepare}_state" 2>/dev/null)" = open ]; then
                    echo "Ada reload refused before shutdown. Restoring the stopped services and modules." >&2
                    restore_before_prepare
                else
                    echo "Ada shutdown is unconfirmed. The GPU is still bound; admission may be frozen." >&2
                fi
                exit "$result"
            }
        fi
    fi
    # The standard-path aliases keep the old inodes across a reload; drop them now and rebind after insmod.
    mountpoint -q /dev/nvidiactl 2>/dev/null && REBIND=1
    if ! sudo bash tools/bind_dev_nodes.sh --unbind; then
        echo "failed to unbind /dev/nvidia* node aliases; aborting reload" >&2
        [ -z "$prepare" ] || echo "Ada shutdown was confirmed; the GPU is still bound with admission frozen." >&2
        exit 1
    fi
    if [ -e "$DRIVER/$NV_RS_DEV_RELOAD_BDF" ]; then
        # The privileged shell receives the BDF and sysfs path as positional arguments.
        # shellcheck disable=SC2016
        module_step "unbind $NV_RS_DEV_RELOAD_BDF" sh -c 'printf "%s\n" "$1" > "$2"' \
            sh "$NV_RS_DEV_RELOAD_BDF" "$DRIVER/unbind" || {
                result=$?
                if [ -n "$prepare" ] && [ -e "$DRIVER/$NV_RS_DEV_RELOAD_BDF" ]; then
                    echo "Ada shutdown was confirmed; the GPU is still bound with admission frozen." >&2
                fi
                exit "$result"
            }
        if [ -e "$DRIVER/$NV_RS_DEV_RELOAD_BDF" ]; then
            echo "GPU is still bound" >&2
            [ -z "$prepare" ] || echo "Ada shutdown was confirmed; admission remains frozen." >&2
            exit 1
        fi
    fi
    module_step "rmmod nvidia_rs" rmmod nvidia_rs || exit "$?"
    [ -e /sys/module/nvidia_rs ] && { echo "nvidia_rs is still loaded"; exit 1; }
fi

[ "$UNLOAD_ONLY" -eq 0 ] || exit 0
module_step "insmod $KO" insmod "$KO" "$@" || exit "$?"
if [ "$RELOAD_MODESET" -ne 0 ]; then
    # shellcheck disable=SC2086
    module_step "insmod $MODESET_KO" insmod "$MODESET_KO" $MODESET_ARGS || exit "$?"
fi
if [ "$RELOAD_DRM" -ne 0 ]; then
    # shellcheck disable=SC2086
    module_step "insmod $DRM_KO" insmod "$DRM_KO" $DRM_ARGS || exit "$?"
fi
sudo udevadm settle || exit 1
if [ "$REBIND" -ne 0 ]; then
    sudo bash tools/bind_dev_nodes.sh --bind || exit 1
fi
sudo journalctl -k --no-pager --since "$STAMP" -g 'nvidia_rs' | grep -v 'TRACE' | tail -40
if [ -e /dev/nvidia-modeset ]; then
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm /dev/nvidia-modeset 2>&1
else
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm 2>&1
fi
sh tools/dev_health.sh post
