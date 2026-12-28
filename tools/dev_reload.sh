#!/bin/sh
# Replaces the loaded nvidia_rs with a fresh build, without a reboot.
#
#   NV_RS_DEV_RELOAD_BDF=0000:01:00.0 sh tools/dev_reload.sh [path/to/nvidia_rs.ko] [extra module parameters...]
#
# NV_RS_DEV_RELOAD_BDF is required and names the only GPU this script may unbind; it also becomes
# pci_target. Serialize this script with PCI bind/unbind and hotplug because driver unregister
# can detach devices bound after the final inventory check. Extra parameters are passed to insmod
# as given (for example dyndbg=+p, which needs CONFIG_DYNAMIC_DEBUG).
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
# Staged ELF modules (section table and symbol table) are validated with readelf before
# teardown; multi-module reloads also verify ABI via tools/check_module_pair.py (requires python3).
# flock is required: without it two concurrent reloads could not be serialized.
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
check_binding_scope() {
    for bound in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ -e "$bound" ] || continue
        [ "${bound##*/}" = "$1" ] && continue
        if [ -n "$1" ]; then
            echo "refusing: nvidia_rs is also bound to ${bound##*/}; only $1 is allowed" >&2
        else
            echo "refusing: nvidia_rs is also bound to ${bound##*/}; module removal requires no PCI bindings" >&2
        fi
        return 1
    done
    return 0
}
selected_device="/sys/bus/pci/drivers/nvidia_rs/$NV_RS_DEV_RELOAD_BDF"
read_selected_binding() {
    if [ -e "$selected_device" ]; then
        # The driver symlink is recreated on bind. The PCI device it points to
        # can survive an unbind and rebind, so stat the link itself.
        stat -c '%d:%i' -- "$selected_device"
    else
        printf 'unbound\n'
    fi
}
initial_binding=$(read_selected_binding) || exit 2
selected_binding_matches() {
    current_binding=$(read_selected_binding) && [ "$current_binding" = "$initial_binding" ]
}
KO=kernel-open/nvidia_rs.ko
# A leading name=value is a module parameter, not the module path.
case "${1:-}" in ""|*=*) ;; *) KO=$1; shift ;; esac
KO_DIR=$(dirname "$KO")
MODESET_KO="$KO_DIR/nvidia_rs_modeset.ko"
DRM_KO="$KO_DIR/nvidia_rs_drm.ko"
set -- "pci_target=$NV_RS_DEV_RELOAD_BDF" runtime_engines=1 "$@"
# Kernel module parameters are applied in order, so the last pci_target= wins.
# The kernel treats '-' and '_' in parameter names as equivalent, so pci-target=
# overrides the same parameter; both spellings feed the recovery guard value.
EFFECTIVE_PCI_TARGET=$NV_RS_DEV_RELOAD_BDF
for arg in "$@"; do
    case "$arg" in
    pci_target=*|pci-target=*) EFFECTIVE_PCI_TARGET=${arg#*=} ;;
    esac
done
STAMP=$(date '+%Y-%m-%d %H:%M:%S')

[ -f "$KO" ] || { echo "missing $KO (make CONFIG_DEBUG_INFO_BTF_MODULES= modules)"; exit 2; }

# Serialize concurrent reloads so two runs cannot race teardown, rollback, or module loads.
# Keep the lock file mode 0600 (root-owned under /run) so unrelated local users cannot open
# and flock it to block authorized reloads.
LOCK_HELPER_DIR=
LOCK_HELPER_PID=
LOCK_HELPER_READY=0
LOCK_HOLD_OPEN=0
STAGE_DIR=
REPORT_REMOVED_BRIDGES_ON_EXIT=0
RESTORE_PERSIST_ON_EXIT=0
PERSISTENCE_MARKER="/run/nv-rs-persistenced-restart"
on_exit() {
    exit_rc=$?
    trap - 0
    if [ "$REPORT_REMOVED_BRIDGES_ON_EXIT" -ne 0 ]; then
        report_removed_bridges
    fi
    if [ "$RESTORE_PERSIST_ON_EXIT" -ne 0 ]; then
        restore_persistence || { [ "$exit_rc" -ne 0 ] || exit_rc=1; }
    fi
    [ -z "$STAGE_DIR" ] || rm -rf "$STAGE_DIR"
    if [ "$LOCK_HOLD_OPEN" -ne 0 ]; then
        exec 8>&-
        LOCK_HOLD_OPEN=0
    fi
    if [ -n "$LOCK_HELPER_PID" ]; then
        if [ "$LOCK_HELPER_READY" -eq 0 ]; then
            kill "$LOCK_HELPER_PID" 2>/dev/null || :
        fi
        wait "$LOCK_HELPER_PID" 2>/dev/null || :
    fi
    [ -z "$LOCK_HELPER_DIR" ] || rm -rf "$LOCK_HELPER_DIR"
    exit "$exit_rc"
}
trap on_exit 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# tools/gpu_binding.py and tools/dual_gpu_parity.py lock the same canonical file; no
# environment override may split the host exclusion lock authority.
LOCK_FILE="/run/nv-rs-dev-reload.lock"
command -v flock >/dev/null 2>&1 || {
    echo "refusing: flock is needed to serialize reloads; no reload attempted" >&2
    exit 1
}
if [ -L "$LOCK_FILE" ]; then
    echo "refusing: reload lock $LOCK_FILE is a symlink" >&2
    exit 1
fi
LOCK_DIR=$(dirname "$LOCK_FILE")
if [ -w "$LOCK_DIR" ]; then
    if [ ! -e "$LOCK_FILE" ]; then
        (umask 077; set -C; : > "$LOCK_FILE") 2>/dev/null || [ -e "$LOCK_FILE" ] || {
            echo "cannot create reload lock $LOCK_FILE; no reload attempted" >&2
            exit 1
        }
    fi
    if [ -L "$LOCK_FILE" ] || [ ! -f "$LOCK_FILE" ]; then
        echo "refusing: reload lock $LOCK_FILE is not a regular file" >&2
        exit 1
    fi
    chmod 0600 "$LOCK_FILE" 2>/dev/null || :
    exec 9<"$LOCK_FILE" || {
        echo "cannot open reload lock $LOCK_FILE; no reload attempted" >&2
        exit 1
    }
    if ! flock -n 9; then
        echo "refusing: another dev_reload.sh is already running, or dual_gpu_parity.py ($LOCK_FILE)" >&2
        exit 2
    fi
else
    # Non-writable lock directory (e.g. /run as a non-root sudoer): keep the lock file
    # root-owned 0600 and hold flock in a sudo helper synchronized over private FIFOs so
    # the lock releases automatically when this script exits.
    LOCK_HELPER_DIR=$(mktemp -d "${TMPDIR:-/tmp}/nv-rs-dev-reload-lock.XXXXXX") || {
        echo "cannot create lock helper directory; no reload attempted" >&2
        exit 1
    }
    mkfifo -m 0600 "$LOCK_HELPER_DIR/ready" "$LOCK_HELPER_DIR/hold" || {
        echo "cannot prepare lock helper pipes; no reload attempted" >&2
        exit 1
    }
    exec 8<>"$LOCK_HELPER_DIR/hold"
    LOCK_HOLD_OPEN=1
    (
        exec 8<&-
        exec sudo sh -c '
            umask 077
            if [ -L "$1" ]; then printf "symlink\n"; exit 1; fi
            if [ ! -e "$1" ]; then
                (set -C; : > "$1") 2>/dev/null || [ -e "$1" ] || { printf "create\n"; exit 1; }
            fi
            if [ -L "$1" ] || [ ! -f "$1" ]; then printf "notreg\n"; exit 1; fi
            chmod 0600 "$1" 2>/dev/null || :
            exec 9<"$1" || { printf "open\n"; exit 1; }
            if ! flock -n 9; then printf "busy\n"; exit 2; fi
            exec 7<"$2" || { printf "hold\n"; exit 1; }
            printf "ok\n"
            cat <&7 >/dev/null 2>&1
        ' _ "$LOCK_FILE" "$LOCK_HELPER_DIR/hold"
    ) > "$LOCK_HELPER_DIR/ready" &
    LOCK_HELPER_PID=$!
    IFS= read -r lock_status < "$LOCK_HELPER_DIR/ready" || lock_status=
    LOCK_HELPER_READY=1
    case "$lock_status" in
    ok) ;;
    busy)
        echo "refusing: another dev_reload.sh is already running, or dual_gpu_parity.py ($LOCK_FILE)" >&2
        exit 2
        ;;
    symlink)
        echo "refusing: reload lock $LOCK_FILE is a symlink" >&2
        exit 1
        ;;
    notreg)
        echo "refusing: reload lock $LOCK_FILE is not a regular file" >&2
        exit 1
        ;;
    *)
        echo "cannot acquire reload lock $LOCK_FILE; no reload attempted" >&2
        exit 1
        ;;
    esac
fi

# The GPUs on nvidia_rs apart from the selected one, in every PCI domain.
other_gpus() {
    for d in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ ! -e "$d" ] || [ "${d##*/}" = "$NV_RS_DEV_RELOAD_BDF" ] || printf ' %s' "${d##*/}"
    done
}

# Only now, under the lock: until then dual_gpu_parity.py could still leave another GPU bound.
OTHERS=$(other_gpus)
[ -z "$OTHERS" ] || { echo "refusing: nvidia_rs is also bound to$OTHERS; only $NV_RS_DEV_RELOAD_BDF is allowed"; exit 2; }

bridge_ko() {
    # install.sh copies every module flat into its install directory; a source tree builds
    # each bridge in its own subdirectory.
    if [ -f "$KO_DIR/$1.ko" ]; then
        echo "$KO_DIR/$1.ko"
        return
    fi
    case "$1" in
    nvidia_rs_uvm_bridge) echo "$KO_DIR/uvm_bridge/$1.ko" ;;
    nvidia_rs_modeset_bridge) echo "$KO_DIR/modeset_bridge/$1.ko" ;;
    esac
}

# A module removed before a later unload is refused goes back next to the old core/modeset,
# so it must come from a file of the loaded generation: a rebuilt copy may not match the
# loaded ABI. Searches the installed/DKMS path (modinfo -n) and the supplied build path,
# copies the matching file into the per-run staging directory, and re-verifies srcversion on
# the private copy so a concurrent rebuild cannot invalidate the rollback file.
snapshot_loaded_ko() {
    mod=$1
    fallback=$2
    dest_dir=$3
    want=$(cat "/sys/module/$mod/srcversion" 2>/dev/null) || return 0
    [ -n "$want" ] || return 0
    for src in "$(modinfo -n "$mod" 2>/dev/null)" "$fallback"; do
        [ -f "$src" ] || continue
        [ "$(modinfo -F srcversion "$src" 2>/dev/null)" = "$want" ] || continue
        dest="$dest_dir/$(basename "$src")"
        if cp "$src" "$dest" 2>/dev/null &&
           [ "$(modinfo -F srcversion "$dest" 2>/dev/null)" = "$want" ]; then
            echo "$dest"
            return 0
        fi
        rm -f "$dest"
    done
}

stage_new_ko() {
    if ! cp "$1" "$2"; then
        echo "cannot snapshot $1 before reload; no reload attempted" >&2
        exit 1
    fi
}

# Verify that all staged replacement modules came from one undisturbed build and match each
# other's vermagic and exported/imported nv_rs_* ELF symbols and modversion CRCs before any
# service is stopped or module unloaded.
verify_staged_pair_unchanged() {
    if ! cmp -s "$1" "$2"; then
        echo "refusing: $1 changed while staging replacement modules; retry after the build finishes" >&2
        exit 1
    fi
}

check_staged_pair() {
    consumer=$1
    shift
    if ! python3 -I tools/check_module_pair.py "$consumer" "$@"; then
        echo "refusing: staged $(basename "$consumer") failed ABI check against staged provider(s); no reload attempted" >&2
        exit 1
    fi
}

verify_staged_set() {
    verify_staged_pair_unchanged "$KO" "$KO_SNAP"
    set -- "$KO_SNAP"
    if [ "$RELOAD_MODESET" -ne 0 ]; then
        verify_staged_pair_unchanged "$MODESET_KO" "$MODESET_SNAP"
        set -- "$@" "$MODESET_SNAP"
    fi
    if [ "$RELOAD_DRM" -ne 0 ]; then
        verify_staged_pair_unchanged "$DRM_KO" "$DRM_SNAP"
        set -- "$@" "$DRM_SNAP"
    fi
    for b in $BRIDGES; do
        verify_staged_pair_unchanged "$(bridge_ko "$b")" "$STAGE_DIR/new/$b.ko"
        set -- "$@" "$STAGE_DIR/new/$b.ko"
    done
    command -v readelf >/dev/null 2>&1 || {
        echo "refusing: readelf is needed to validate staged ELF modules; no reload attempted" >&2
        exit 1
    }
    for f in "$@"; do
        if [ "$(head -c 4 "$f" 2>/dev/null | od -An -tx1 | tr -d ' \n')" != 7f454c46 ]; then
            echo "refusing: staged $(basename "$f") is not an ELF object; no reload attempted" >&2
            exit 1
        fi
        diag=$(LC_ALL=C readelf -SW "$f" 2>&1) || {
            echo "refusing: staged $(basename "$f") is not a valid ELF object; no reload attempted" >&2
            exit 1
        }
        case "$diag" in
        *Error:*)
            echo "refusing: staged $(basename "$f") has an unreadable section table; no reload attempted" >&2
            exit 1
            ;;
        esac
        if ! printf '%s\n' "$diag" | grep -q '[[:space:]]SYMTAB[[:space:]]'; then
            echo "refusing: staged $(basename "$f") is missing a symbol table; no reload attempted" >&2
            exit 1
        fi
    done
    [ "$#" -gt 1 ] || return 0
    core_vm=$(modinfo -F vermagic "$KO_SNAP" 2>/dev/null) || core_vm=
    for snap in "$@"; do
        [ "$snap" != "$KO_SNAP" ] || continue
        dep_vm=$(modinfo -F vermagic "$snap" 2>/dev/null) || dep_vm=
        if [ -n "$core_vm" ] || [ -n "$dep_vm" ]; then
            if [ "$dep_vm" != "$core_vm" ]; then
                echo "refusing: staged $(basename "$snap") vermagic ($dep_vm) does not match $(basename "$KO_SNAP") ($core_vm); no reload attempted" >&2
                exit 1
            fi
        fi
    done
    command -v python3 >/dev/null 2>&1 || {
        echo "refusing: python3 is needed to check staged nv_rs_* symbols and modversion CRCs; no reload attempted" >&2
        exit 1
    }
    [ -f tools/check_module_pair.py ] || {
        echo "refusing: missing tools/check_module_pair.py to check staged nv_rs_* symbols and modversion CRCs; no reload attempted" >&2
        exit 1
    }
    if [ "$RELOAD_MODESET" -ne 0 ]; then
        check_staged_pair "$MODESET_SNAP" "$KO_SNAP"
    fi
    if [ "$RELOAD_DRM" -ne 0 ]; then
        if [ "$RELOAD_MODESET" -ne 0 ]; then
            check_staged_pair "$DRM_SNAP" "$KO_SNAP" "$MODESET_SNAP"
        else
            check_staged_pair "$DRM_SNAP" "$KO_SNAP"
        fi
    fi
    for b in $BRIDGES; do
        check_staged_pair "$STAGE_DIR/new/$b.ko" "$KO_SNAP"
    done
}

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

# Carry the live UVM sysfs compatibility setting either way (default on, opt-out =0). An
# explicit uvm_sysfs_compat=... argument overrides it and is not duplicated.
have_uvm_param=0
for a in "$@"; do
    case "$a" in uvm_sysfs_compat=*) have_uvm_param=1 ;; esac
done
if [ "$have_uvm_param" = 0 ]; then
    v=$(read_bool_param /sys/module/nvidia_rs/parameters/uvm_sysfs_compat)
    [ -z "$v" ] || set -- "uvm_sysfs_compat=$v" "$@"
fi

if [ -e /sys/module/nvidia_rs_modeset ]; then
    [ -f "$MODESET_KO" ] || { echo "missing $MODESET_KO (needed to reload loaded nvidia_rs_modeset)"; exit 2; }
    RELOAD_MODESET=1
    for p in virtual_display modeset_sysfs_compat; do
        v=$(read_bool_param "/sys/module/nvidia_rs_modeset/parameters/$p")
        [ -n "$v" ] && MODESET_ARGS="$MODESET_ARGS $p=$v"
    done
    for p in virtual_heads max_alloc_mb; do
        param="/sys/module/nvidia_rs_modeset/parameters/$p"
        if [ -r "$param" ]; then
            v=$(cat "$param" 2>/dev/null)
            case "$v" in ''|*[!0-9]*) ;; *) MODESET_ARGS="$MODESET_ARGS $p=$v" ;; esac
        fi
    done
fi

if [ -e /sys/module/nvidia_rs_drm ]; then
    [ -f "$DRM_KO" ] || { echo "missing $DRM_KO (needed to reload loaded nvidia_rs_drm)"; exit 2; }
    RELOAD_DRM=1
    for p in modeset fbdev compat_drm_name; do
        v=$(read_bool_param "/sys/module/nvidia_rs_drm/parameters/$p")
        [ -n "$v" ] && DRM_ARGS="$DRM_ARGS $p=$v"
    done
fi

# install.sh also loads the optional UVM/modeset bridges. Each holds a reference on nvidia_rs,
# so the core cannot be removed while one is loaded: unload them before teardown starts and
# load the rebuilt ones after the new core is in.
# A module stacked on a bridge (for example a stock nvidia-uvm) would make its rmmod fail
# after teardown has started, so refuse before anything is touched.
BRIDGES=
for b in nvidia_rs_uvm_bridge nvidia_rs_modeset_bridge; do
    [ -e "/sys/module/$b" ] || continue
    [ -f "$(bridge_ko "$b")" ] || { echo "missing $(bridge_ko "$b") (needed to reload loaded $b)"; exit 2; }
    users=
    for h in "/sys/module/$b/holders"/*; do
        [ -e "$h" ] && users="$users ${h##*/}"
    done
    [ -z "$users" ] || { echo "refusing: $b is in use by:$users (unload those first)"; exit 2; }
    BRIDGES="$BRIDGES $b"
done
# Any other module on the core (for example nvidia_rs_peermem) is not reloaded here and would
# make the core rmmod fail after the GPU is unbound.
users=
for h in /sys/module/nvidia_rs/holders/*; do
    [ -e "$h" ] || continue
    case "${h##*/}" in
    nvidia_rs_drm|nvidia_rs_modeset|nvidia_rs_uvm_bridge|nvidia_rs_modeset_bridge) ;;
    *) users="$users ${h##*/}" ;;
    esac
done
[ -z "$users" ] || { echo "refusing: nvidia_rs is in use by:$users (unload those first)"; exit 2; }

# Puts back the bridges this run removed, from snapshotted files of the loaded generation,
# while the old core is still in. A bridge without such a file is reported instead of
# loading the rebuilt one.
restore_removed_bridges() {
    for r in $REMOVED_BRIDGES; do
        case "$r" in
        nvidia_rs_uvm_bridge) f=$UVM_BRIDGE_OLD_SNAP ;;
        *) f=$MODESET_BRIDGE_OLD_SNAP ;;
        esac
        if [ -z "$f" ]; then
            echo "$r was unloaded and no module file matches the loaded build; load it again by hand" >&2
        else
            sudo insmod "$f" || echo "failed to restore $r from $f; load it again by hand" >&2
        fi
    done
    # Each bridge is back or was named above.
    REMOVED_BRIDGES=
}

# Bridges this run unloaded that are still out. Named on every exit after teardown starts,
# because a later run only finds bridges that are loaded. Only reports; loads nothing.
report_removed_bridges() {
    [ -z "$REMOVED_BRIDGES" ] || echo "left unloaded:$REMOVED_BRIDGES (load them again by hand)" >&2
}

sh tools/dev_health.sh pre || { echo "health check failed: no reload attempted"; exit 1; }

# Snapshot all replacement and loaded-generation rollback modules into a private per-run
# directory before stopping services or unloading anything, so a concurrent rebuild cannot
# mix mismatched modeset/DRM builds or overwrite rollback copies mid-reload.
STAGE_DIR=$(mktemp -d "${TMPDIR:-/tmp}/nv-rs-dev-reload.XXXXXX") || {
    echo "cannot create staging directory; no reload attempted" >&2
    exit 1
}
mkdir -p "$STAGE_DIR/new" "$STAGE_DIR/old" || {
    echo "cannot prepare staging directory; no reload attempted" >&2
    exit 1
}
KO_SNAP="$STAGE_DIR/new/$(basename "$KO")"
stage_new_ko "$KO" "$KO_SNAP"
MODESET_SNAP=
DRM_SNAP=
DRM_OLD_SNAP=
UVM_BRIDGE_OLD_SNAP=
MODESET_BRIDGE_OLD_SNAP=
if [ "$RELOAD_MODESET" -ne 0 ]; then
    MODESET_SNAP="$STAGE_DIR/new/nvidia_rs_modeset.ko"
    stage_new_ko "$MODESET_KO" "$MODESET_SNAP"
fi
if [ "$RELOAD_DRM" -ne 0 ]; then
    DRM_SNAP="$STAGE_DIR/new/nvidia_rs_drm.ko"
    stage_new_ko "$DRM_KO" "$DRM_SNAP"
    DRM_OLD_SNAP=$(snapshot_loaded_ko nvidia_rs_drm "$DRM_KO" "$STAGE_DIR/old")
fi
for b in $BRIDGES; do
    stage_new_ko "$(bridge_ko "$b")" "$STAGE_DIR/new/$b.ko"
    case "$b" in
    nvidia_rs_uvm_bridge)
        UVM_BRIDGE_OLD_SNAP=$(snapshot_loaded_ko "$b" "$(bridge_ko "$b")" "$STAGE_DIR/old") ;;
    nvidia_rs_modeset_bridge)
        MODESET_BRIDGE_OLD_SNAP=$(snapshot_loaded_ko "$b" "$(bridge_ko "$b")" "$STAGE_DIR/old") ;;
    esac
done
verify_staged_set

holders() {
    for p in /proc/[0-9]*; do
        if sudo ls -l "$p/fd" 2>/dev/null | grep -Eq 'nvidia-rs|/dev/nvidia(ctl|[0-9]|-uvm|-modeset)'; then
            echo "  ${p#/proc/} $(cat "$p/comm" 2>/dev/null)"
        fi
    done
}

rmmod_wait() {
    mod="$1"
    sudo rmmod "$mod" 8>&- 9<&- &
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

# True when the saved alias set includes an alias whose unbind removes the
# capability nodes. Recovery must restore those nodes without widening the
# saved alias set with extra aliases.
saved_aliases_need_caps() {
    case " $SAVED_ALIASES " in
    *" nvidiactl "*|*" nvidia-uvm "*) return 0 ;;
    esac
    return 1
}

# A saved GPU pin is alias=BDF,BINDING,PCI,MINOR. BINDING identifies the
# driver link when the alias was snapshotted; recovery rebuilds it from the
# current binding while requiring the saved BDF, PCI identity and minor.
valid_saved_gpu_pin() {
    spec=$1
    case "$spec" in *=*) ;; *) return 1 ;; esac
    alias=${spec%%=*}
    rest=${spec#*=}
    case "$alias" in nvidia[0-9]*) ;; *) return 1 ;; esac
    digits=${alias#nvidia}
    case "$digits" in ''|*[!0-9]*) return 1 ;; 0) ;; 0*) return 1 ;; esac
    IFS=, read -r bdf binding pci minor extra <<EOF
$rest
EOF
    [ -n "${bdf:-}" ] && [ -n "${binding:-}" ] && [ -n "${pci:-}" ] &&
        [ -n "${minor:-}" ] && [ -z "${extra:-}" ] || return 1
    case "$bdf" in
        [0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f].[0-7]) ;;
        *) return 1 ;;
    esac
    case "$binding" in *[!0-9:]*|:*|*:|*:*:*) return 1 ;; esac
    printf '%s\n' "$binding" | grep -Eq '^[0-9]+:[0-9]+$' || return 1
    printf '%s\n' "$pci" | grep -Eq '^0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+$' || return 1
    case "$minor" in ''|*[!0-9]*) return 1 ;; 0) ;; 0*) return 1 ;; esac
    [ "$digits" = "$minor" ] || return 1
    return 0
}

# Reads the live PCI identity of the device at a BDF, as bind_dev_nodes.sh
# does. Fails closed when any attribute cannot be read.
live_gpu_pci_identity() {
    live_pci_bdf=$1
    live_pci_dir="/sys/bus/pci/devices/$live_pci_bdf"
    [ -r "$live_pci_dir/vendor" ] && [ -r "$live_pci_dir/device" ] &&
        [ -r "$live_pci_dir/subsystem_vendor" ] && [ -r "$live_pci_dir/subsystem_device" ] || return 1
    live_vendor=$(cat "$live_pci_dir/vendor" 2>/dev/null) || return 1
    live_device=$(cat "$live_pci_dir/device" 2>/dev/null) || return 1
    live_subsystem_vendor=$(cat "$live_pci_dir/subsystem_vendor" 2>/dev/null) || return 1
    live_subsystem_device=$(cat "$live_pci_dir/subsystem_device" 2>/dev/null) || return 1
    printf '%s:%s:%s:%s\n' "$live_vendor" "$live_device" "$live_subsystem_vendor" "$live_subsystem_device"
}

saved_gpu_pin_for() {
    look_alias=$1
    found_pin=
    while IFS= read -r spec; do
        [ -n "$spec" ] || continue
        [ "${spec%%=*}" = "$look_alias" ] || continue
        [ -z "$found_pin" ] || return 1
        found_pin=$spec
    done <<EOF
$SAVED_GPU_PINS
EOF
    [ -n "$found_pin" ] || return 1
    printf '%s\n' "$found_pin"
}

live_gpu_minor() {
    live_minor_bdf=$1
    live_minor_info="/proc/driver/nvidia/gpus/$live_minor_bdf/information"
    live_minor=
    if [ -r "$live_minor_info" ]; then
        live_minor=$(awk '/^Device Minor:[[:space:]]/ { print $3 }' "$live_minor_info" 2>/dev/null || true)
        case "$live_minor" in
            ''|*[!0-9]*|0?*) live_minor= ;;
            *) printf '%s\n' "$live_minor"; return 0 ;;
        esac
    fi
    live_minor_helper="$(dirname "$0")/nvdriver_gpu_minor.py"
    [ -r "$live_minor_helper" ] || return 1
    live_minor=$(timeout -k 1 5 python3 "$live_minor_helper" "$live_minor_bdf" 2>/dev/null) || return 1
    case "$live_minor" in
        ''|*[!0-9]*|0?*) return 1 ;;
    esac
    printf '%s\n' "$live_minor"
}

validate_saved_gpu_identity() {
    for alias in $SAVED_ALIASES; do
        case "$alias" in
            nvidia[0-9]*)
                spec=$(saved_gpu_pin_for "$alias") || {
                    echo "refusing: saved GPU alias /dev/$alias has no recorded GPU identity; cannot verify the recovered GPU" >&2
                    return 1
                }
                valid_saved_gpu_pin "$spec" || {
                    echo "refusing: saved GPU alias /dev/$alias has an invalid GPU identity record" >&2
                    return 1
                }
                rest=${spec#*=}
                pin_bdf=${rest%%,*}
                if [ "$pin_bdf" != "$NV_RS_DEV_RELOAD_BDF" ]; then
                    echo "refusing: saved GPU alias /dev/$alias is pinned to $pin_bdf, not $NV_RS_DEV_RELOAD_BDF" >&2
                    return 1
                fi
                # Refuse before persistence teardown or prepare_remove when a
                # different device is already bound at this BDF. An unbound
                # original device is still recovered by the post-reload pin check.
                if [ -e "/sys/bus/pci/drivers/nvidia_rs/$pin_bdf" ]; then
                    pin_rest=${rest#*,}
                    pin_pci=${pin_rest#*,}
                    pin_minor=${pin_pci##*,}
                    pin_pci=${pin_pci%%,*}
                    live_pci=$(live_gpu_pci_identity "$pin_bdf") || {
                        echo "refusing: cannot read live PCI identity for bound GPU at $pin_bdf to verify /dev/$alias" >&2
                        return 1
                    }
                    if [ "$live_pci" != "$pin_pci" ]; then
                        echo "refusing: bound GPU at $pin_bdf has PCI identity $live_pci, not the retained $pin_pci for /dev/$alias" >&2
                        return 1
                    fi
                    live_minor=$(live_gpu_minor "$pin_bdf") || {
                        echo "refusing: cannot verify the live GPU minor at $pin_bdf for /dev/$alias" >&2
                        return 1
                    }
                    if [ "$live_minor" != "$pin_minor" ]; then
                        echo "refusing: bound GPU at $pin_bdf owns GPU minor $live_minor, not the retained minor $pin_minor for /dev/$alias" >&2
                        return 1
                    fi
                fi ;;
        esac
    done
    while IFS= read -r spec; do
        [ -n "$spec" ] || continue
        valid_saved_gpu_pin "$spec" || {
            echo "refusing: malformed saved GPU identity record" >&2
            return 1
        }
        alias=${spec%%=*}
        case " $SAVED_ALIASES " in
            *" $alias "*) ;;
            *)
                echo "refusing: saved GPU identity for /dev/$alias has no matching alias record" >&2
                return 1 ;;
        esac
    done <<EOF
$SAVED_GPU_PINS
EOF
    return 0
}

# Newly snapshotted GPU alias pins belong to the module's effective PCI target.
# Refuse a pci_target override that would carry a pinned alias obligation to a
# different GPU before persistence teardown or prepare_remove.
validate_saved_gpu_pin_targets() {
    while IFS= read -r spec; do
        [ -n "$spec" ] || continue
        valid_saved_gpu_pin "$spec" || {
            echo "refusing: malformed saved GPU identity record" >&2
            return 1
        }
        pin_alias=${spec%%=*}
        pin_rest=${spec#*=}
        pin_bdf=${pin_rest%%,*}
        if [ "$pin_bdf" != "$EFFECTIVE_PCI_TARGET" ]; then
            echo "refusing: saved GPU alias /dev/$pin_alias is pinned to $pin_bdf, which requires effective pci_target=$pin_bdf, not $EFFECTIVE_PCI_TARGET" >&2
            return 1
        fi
    done <<EOF
$SAVED_GPU_PINS
EOF
    return 0
}

build_current_gpu_pin() {
    spec=$1
    valid_saved_gpu_pin "$spec" || {
        echo "refusing: malformed saved GPU identity record" >&2
        return 1
    }
    alias=${spec%%=*}
    rest=${spec#*=}
    IFS=, read -r bdf _ pci minor _ <<EOF
$rest
EOF
    link="/sys/bus/pci/drivers/nvidia_rs/$bdf"
    if [ ! -e "$link" ]; then
        echo "cannot verify GPU for /dev/$alias: no nvidia_rs binding at $bdf; retry after the GPU binds" >&2
        return 1
    fi
    binding=$(stat -c '%d:%i' -- "$link" 2>/dev/null) || binding=
    case "$binding" in *[!0-9:]*|:*|*:|*:*:*|'')
        echo "cannot verify GPU for /dev/$alias: cannot identify the PCI binding at $bdf" >&2
        return 1 ;;
    esac
    printf '%s=%s,%s,%s,%s\n' "$alias" "$bdf" "$binding" "$pci" "$minor"
}

apply_saved_aliases() (
    mode=$1
    set -f
    # The helper only emits validated basenames; keep splitting local to this subshell.
    if [ "$mode" = --unbind ]; then
        # shellcheck disable=SC2086
        set -- "$mode" --only $SAVED_ALIASES
        while IFS= read -r mount_spec; do
            [ -n "$mount_spec" ] || continue
            set -- "$@" --expect-mount "$mount_spec"
        done <<EOF
$SAVED_ALIAS_MOUNTS
EOF
    else
        # Retained aliases replayed from an interrupted reload must not replace
        # a mount another manager published at the same path.
        if [ "$ALIAS_RECOVERY" -ne 0 ]; then
            # shellcheck disable=SC2086
            set -- "$mode" --only $SAVED_ALIASES --recover
            # The reload's selective unbind removed the capability nodes when
            # nvidiactl or nvidia-uvm was selected; replaying aliases in
            # recovery mode must put them back without changing the alias set.
            if saved_aliases_need_caps; then
                set -- "$@" --restore-caps
            fi
        else
            # shellcheck disable=SC2086
            set -- "$mode" --only $SAVED_ALIASES
        fi
        while IFS= read -r saved_pin; do
            [ -n "$saved_pin" ] || continue
            current_pin=$(build_current_gpu_pin "$saved_pin") || return 1
            set -- "$@" --pin "$current_pin"
        done <<EOF
$SAVED_GPU_PINS
EOF
    fi
    sudo bash tools/bind_dev_nodes.sh "$@" || return 1
    [ "$mode" = --bind ] || return 0
    # Alias recovery is complete for this BDF; a pending daemon obligation
    # remains recorded separately in the marker.
    clear_persistence_restart_aliases || return 1
)

# Another GPU can have been bound by hand since the check under the lock, and rmmod would take it too.
stop_if_shared() {
    OTHERS=$(other_gpus)
    [ -n "$OTHERS" ] || return 0
    echo "refusing: nvidia_rs is now also bound to$OTHERS; not attempting $1." >&2
    restore_removed_bridges
    if [ "$GP107_PREPARED" -eq 0 ] && [ -n "$SAVED_ALIASES" ]; then
        apply_saved_aliases --bind
    fi
    report_reload_recovery still-bound
    if [ "$GP107_PREPARED" -eq 0 ]; then
        restore_persistence || :
    fi
    exit 1
}

restore_scope_aliases() {
    [ -n "$SAVED_ALIASES" ] || return 0
    if [ "$1" = still-bound ] && [ "$GP107_PREPARED" -eq 0 ] &&
        [ "$initial_binding" != unbound ] && selected_binding_matches &&
        apply_saved_aliases --bind; then
        return 0
    fi
    echo "After verifying the original device nodes are available again, restore the saved aliases:" >&2
    (
        set -f
        joined=
        # shellcheck disable=SC2086
        for alias in $SAVED_ALIASES; do joined="$joined $alias"; done
        recover=
        restore_caps=
        [ "$ALIAS_RECOVERY" -eq 0 ] || recover=" --recover"
        if [ "$ALIAS_RECOVERY" -ne 0 ] && saved_aliases_need_caps; then
            restore_caps=" --restore-caps"
        fi
        pin_args=
        while IFS= read -r saved_pin; do
            [ -n "$saved_pin" ] || continue
            saved_alias=${saved_pin%%=*}
            if current_pin=$(build_current_gpu_pin "$saved_pin" 2>/dev/null); then
                pin_args="$pin_args --pin $current_pin"
            else
                echo "Before restoring /dev/$saved_alias, verify its recorded GPU identity after the GPU binds." >&2
            fi
        done <<EOF
$SAVED_GPU_PINS
EOF
        # The snapshot contains only validated alias names.
        printf '  sudo bash tools/bind_dev_nodes.sh --bind --only%s%s%s%s\n' "$joined" "$recover" "$restore_caps" "$pin_args"
    ) >&2
}

# Persistence marker records are grouped per BDF: a bdf= line starts a record,
# followed by an optional restart= line for the daemon obligation and alias=
# lines for saved alias mount identities. Updating one BDF keeps every other
# BDF's outstanding obligation intact. Restart cancellation and alias recovery
# are separate so one cannot discard the other's pending obligation.
rewrite_persistence_marker() {
    op=$1
    restart_arg=${2:-}
    mounts=${3:-}
    gpu_pins=${4:-}
    sudo sh -c '
        umask 077
        marker=$1
        bdf=$2
        op=$3
        restart_arg=$4
        mounts=$5
        gpu_pins=$6
        if [ -e "$marker" ] || [ -L "$marker" ]; then
            [ -f "$marker" ] && [ ! -L "$marker" ] || exit 1
        fi
        # Read the whole marker before deriving or writing any records: a
        # partial read must fail closed with the existing marker untouched
        # instead of rewriting it from only the records seen so far.
        marker_exists=0
        marker_contents=
        if [ -e "$marker" ]; then
            marker_exists=1
            marker_contents=$(cat -- "$marker") || exit 1
        fi
        restart=
        aliases=
        pins=
        current_bdf=
        if [ "$marker_exists" -eq 1 ]; then
            while IFS= read -r line; do
                case "$line" in
                    "") ;;
                    bdf=*) current_bdf=${line#bdf=} ;;
                    restart=*)
                        [ -n "$current_bdf" ] || exit 1
                        [ "$current_bdf" = "$bdf" ] && restart=$line ;;
                    alias=*)
                        [ -n "$current_bdf" ] || exit 1
                        if [ "$current_bdf" = "$bdf" ]; then
                            aliases=${aliases:+$aliases
}$line
                        fi ;;
                    pin=*)
                        [ -n "$current_bdf" ] || exit 1
                        if [ "$current_bdf" = "$bdf" ]; then
                            pins=${pins:+$pins
}$line
                        fi ;;
                    *) exit 1 ;;
                esac
            done <<EOF
$marker_contents
EOF
        fi
        new_restart=
        new_aliases=
        new_pins=
        case "$op" in
            restart)
                new_restart="restart=$restart_arg"
                if [ -n "$mounts" ]; then
                    new_aliases=$(printf "%s\n" "$mounts" | while IFS= read -r line; do
                        [ -z "$line" ] || printf "alias=%s\n" "$line"
                    done)
                    new_pins=$(printf "%s\n" "$gpu_pins" | while IFS= read -r line; do
                        [ -z "$line" ] || printf "pin=%s\n" "$line"
                    done)
                else
                    new_aliases=$aliases
                    new_pins=$pins
                fi ;;
            alias)
                new_restart=$restart
                if [ -n "$mounts" ]; then
                    new_aliases=$(printf "%s\n" "$mounts" | while IFS= read -r line; do
                        [ -z "$line" ] || printf "alias=%s\n" "$line"
                    done)
                    new_pins=$(printf "%s\n" "$gpu_pins" | while IFS= read -r line; do
                        [ -z "$line" ] || printf "pin=%s\n" "$line"
                    done)
                else
                    new_aliases=$aliases
                    new_pins=$pins
                fi ;;
            clear-restart) new_aliases=$aliases; new_pins=$pins ;;
            clear-aliases) new_restart=$restart ;;
            *) exit 1 ;;
        esac
        if [ "$op" = clear-restart ] || [ "$op" = clear-aliases ]; then
            [ "$marker_exists" -eq 1 ] || exit 0
        fi
        tmp="$marker.tmp.$$"
        fail_marker() {
            rm -f -- "$tmp"
            exit 1
        }
        wrote=0
        emitted=0
        current_bdf=
        in_target=0
        if [ "$marker_exists" -eq 1 ]; then
            {
                while IFS= read -r line; do
                    case "$line" in
                        "") ;;
                        bdf=*)
                            current_bdf=${line#bdf=}
                            in_target=0
                            if [ "$current_bdf" = "$bdf" ]; then
                                if [ "$emitted" -eq 0 ] && { [ -n "$new_restart" ] || [ -n "$new_aliases" ] || [ -n "$new_pins" ]; }; then
                                    printf "bdf=%s\n" "$bdf" || fail_marker
                                    [ -z "$new_restart" ] || printf "%s\n" "$new_restart" || fail_marker
                                    [ -z "$new_aliases" ] || printf "%s\n" "$new_aliases" || fail_marker
                                    [ -z "$new_pins" ] || printf "%s\n" "$new_pins" || fail_marker
                                    wrote=1
                                fi
                                emitted=1
                                in_target=1
                            else
                                printf "%s\n" "$line" || fail_marker
                                wrote=1
                            fi ;;
                        *)
                            [ "$in_target" -eq 1 ] || printf "%s\n" "$line" || fail_marker ;;
                    esac
                done <<EOF
$marker_contents
EOF
                if [ "$emitted" -eq 0 ] && { [ -n "$new_restart" ] || [ -n "$new_aliases" ] || [ -n "$new_pins" ]; }; then
                    printf "bdf=%s\n" "$bdf" || fail_marker
                    [ -z "$new_restart" ] || printf "%s\n" "$new_restart" || fail_marker
                    [ -z "$new_aliases" ] || printf "%s\n" "$new_aliases" || fail_marker
                    [ -z "$new_pins" ] || printf "%s\n" "$new_pins" || fail_marker
                    wrote=1
                fi
            } > "$tmp" || fail_marker
        elif [ -n "$new_restart" ] || [ -n "$new_aliases" ] || [ -n "$new_pins" ]; then
            {
                printf "bdf=%s\n" "$bdf" || fail_marker
                [ -z "$new_restart" ] || printf "%s\n" "$new_restart" || fail_marker
                [ -z "$new_aliases" ] || printf "%s\n" "$new_aliases" || fail_marker
                [ -z "$new_pins" ] || printf "%s\n" "$new_pins" || fail_marker
            } > "$tmp" || fail_marker
            wrote=1
        fi
        if [ "$wrote" -eq 0 ]; then
            rm -f -- "$marker" "$tmp"
            exit 0
        fi
        mv -f -- "$tmp" "$marker" || fail_marker
    ' _ "$PERSISTENCE_MARKER" "$NV_RS_DEV_RELOAD_BDF" "$op" "$restart_arg" "$mounts" "$gpu_pins" 2>/dev/null
}

# Record that an active nvidia-persistenced was stopped and must be restored by
# a later successful reload even if this run exits while the GPU is draining.
# The marker carries the BDF and the ActiveEnterTimestamp of the instance this
# run stopped. A later start changes that timestamp, so a subsequent deliberate
# stop can no longer match the marker and is left stopped by later reloads.
record_persistence_restart() {
    active_enter=$1
    [ -n "$active_enter" ] || active_enter=-
    rewrite_persistence_marker restart "$active_enter" "$SAVED_ALIAS_MOUNTS" "$SAVED_GPU_PINS" || {
        echo "cannot record nvidia-persistenced restart obligation at $PERSISTENCE_MARKER" >&2
        return 1
    }
}

# Record the aliases about to be removed independently of any daemon restart
# obligation, so a GP107 draining failure still lets a retry restore them when
# nvidia-persistenced was already inactive. A restart= record for this BDF is
# preserved and other BDF records stay intact. Refuse alias teardown when the
# marker cannot be rewritten.
record_alias_recovery() {
    [ -n "$SAVED_ALIAS_MOUNTS" ] || return 0
    rewrite_persistence_marker alias "" "$SAVED_ALIAS_MOUNTS" "$SAVED_GPU_PINS" || {
        echo "cannot record device alias recovery obligation at $PERSISTENCE_MARKER" >&2
        return 1
    }
}

# Return the stored ActiveEnterTimestamp for this BDF's restart obligation.
# Markers belonging to another BDF are ignored by the BDF/timestamp safeguard.
read_persistence_restart_enter() {
    sudo sh -c 'bdf=; while IFS= read -r line; do case "$line" in bdf=*) bdf=${line#bdf=} ;; restart=*) [ "$bdf" = "$2" ] && { printf "%s\n" "${line#restart=}"; exit 0; } ;; esac; done < "$1"; exit 1' _ \
        "$PERSISTENCE_MARKER" "$NV_RS_DEV_RELOAD_BDF" 2>/dev/null
}

read_persistence_restart_aliases() {
    sudo sh -c 'contents=$(cat -- "$1") || exit 1; bdf=; while IFS= read -r line; do case "$line" in bdf=*) bdf=${line#bdf=} ;; alias=*) [ "$bdf" = "$2" ] && printf "%s\n" "${line#alias=}" ;; esac; done <<EOF
$contents
EOF
exit 0' _ \
        "$PERSISTENCE_MARKER" "$NV_RS_DEV_RELOAD_BDF" 2>/dev/null
}

read_persistence_gpu_pins() {
    sudo sh -c 'contents=$(cat -- "$1") || exit 1; bdf=; while IFS= read -r line; do case "$line" in bdf=*) bdf=${line#bdf=} ;; pin=*) [ "$bdf" = "$2" ] && printf "%s\n" "${line#pin=}" ;; esac; done <<EOF
$contents
EOF
exit 0' _ \
        "$PERSISTENCE_MARKER" "$NV_RS_DEV_RELOAD_BDF" 2>/dev/null
}

# Merge alias obligations left by an earlier interrupted reload with the mounts
# snapshotted now. A live mount keeps its current identity; an absent alias
# keeps the recorded one so the retry restores it and still verifies mounts
# before removing them.
merge_saved_gpu_pin() {
    merge_pin_alias=$1
    merge_pin_spec=$2
    [ -n "$merge_pin_spec" ] || return 0
    merge_pin_list=
    while IFS= read -r merge_existing_pin; do
        [ -n "$merge_existing_pin" ] || continue
        [ "${merge_existing_pin%%=*}" = "$merge_pin_alias" ] && continue
        merge_pin_list="${merge_pin_list:+$merge_pin_list
}$merge_existing_pin"
    done <<EOF
$SAVED_GPU_PINS
EOF
    SAVED_GPU_PINS="${merge_pin_list:+$merge_pin_list
}$merge_pin_spec"
}

merge_pending_aliases() {
    [ -n "$PENDING_ALIAS_MOUNTS" ] || return 0
    while IFS= read -r pending_line; do
        [ -n "$pending_line" ] || continue
        case "$pending_line" in *=*) ;; *) continue ;; esac
        pending_alias=${pending_line%%=*}
        pending_spec=${pending_line#*=}
        case "$pending_alias" in
            nvidiactl|nvidia-uvm|nvidia-modeset) ;;
            nvidia[0-9]*)
                pending_digits=${pending_alias#nvidia}
                case "$pending_digits" in ''|*[!0-9]*) continue ;; esac ;;
            *) continue ;;
        esac
        case "$pending_spec" in *"$TAB"*) ;; *) continue ;; esac
        pending_mount_id=${pending_spec%%"$TAB"*}
        pending_mount_source=${pending_spec#*"$TAB"}
        case "$pending_mount_id" in ''|*[!0-9]*) continue ;; esac
        [ -n "$pending_mount_source" ] || continue
        pending_gpu_pin=
        if [ -n "$PENDING_GPU_PINS" ]; then
            while IFS= read -r pending_pin; do
                [ -n "$pending_pin" ] || continue
                if [ "${pending_pin%%=*}" = "$pending_alias" ]; then
                    pending_gpu_pin=$pending_pin
                    break
                fi
            done <<EOF
$PENDING_GPU_PINS
EOF
        fi
        # Keep a live mount's current identity, but retain the pending GPU pin
        # so a replacement that published the same alias is still compared
        # against the original BDF, PCI identity and minor.
        merge_saved_gpu_pin "$pending_alias" "$pending_gpu_pin"
        case " $SAVED_ALIASES " in
            *" $pending_alias "*) continue ;;
        esac
        SAVED_ALIASES="${SAVED_ALIASES:+$SAVED_ALIASES }$pending_alias"
        SAVED_ALIAS_MOUNTS="${SAVED_ALIAS_MOUNTS:+$SAVED_ALIAS_MOUNTS
}$pending_line"
        ALIAS_RECOVERY=1
        echo "restoring saved device alias /dev/$pending_alias from an interrupted reload" >&2
    done <<EOF
$PENDING_ALIAS_MOUNTS
EOF
    PENDING_ALIAS_MOUNTS=
    PENDING_GPU_PINS=
}

# Clear only this BDF's daemon restart obligation. Pending alias records stay
# durable until alias recovery succeeds, and other BDF records stay intact.
clear_persistence_restart() {
    rewrite_persistence_marker clear-restart || :
}

# Clear only the alias records for this BDF after aliases were rebound. Another
# BDF's marker records are left intact for that GPU's retry, and a failed clear
# leaves this BDF's alias and restart records in place for the next retry.
clear_persistence_restart_aliases() {
    rewrite_persistence_marker clear-aliases || {
        echo "cannot clear completed device alias records at $PERSISTENCE_MARKER; the marker is preserved, including any restart obligation" >&2
        return 1
    }
}

# Reconsider a marker left by an earlier aborted reload. A pending obligation is
# adopted only once the service is inactive and ActiveEnterTimestamp still matches
# the recorded activation; a later start/stop changes the timestamp, so a
# deliberate stop is still respected. Runs again once a stop job finishes so a
# retry that saw deactivating does not lose the obligation.
reconcile_pending_persistence_restart() {
    if [ "$PERSISTED" -ne 0 ] || [ "$PERSIST_INHERITED" -ne 0 ]; then
        return 0
    fi
    [ -e "$PERSISTENCE_MARKER" ] || [ -L "$PERSISTENCE_MARKER" ] || return 0
    command -v systemctl >/dev/null 2>&1 || return 0
    # Reconcile only this BDF's daemon obligation. A marker recorded for a
    # different BDF, or an alias-only record, has no timestamp to adopt here.
    marker_stored_enter=$(read_persistence_restart_enter) || return 0
    [ -n "$marker_stored_enter" ] || marker_stored_enter=-
    marker_load=$(systemctl show -p LoadState --value nvidia-persistenced 2>/dev/null) || return 0
    case "$marker_load" in
    loaded)
        marker_active=$(systemctl show -p ActiveState --value nvidia-persistenced 2>/dev/null) || return 0
        case "$marker_active" in
        active|reloading)
            # The service is running again: the earlier obligation is satisfied.
            clear_persistence_restart
            ;;
        activating)
            # Activation has not succeeded yet: retain the marker, while
            # stop_persistence continues to refuse teardown during the
            # transition.
            ;;
        inactive)
            marker_enter=$(systemctl show -p ActiveEnterTimestamp --value nvidia-persistenced 2>/dev/null) || return 0
            [ -n "$marker_enter" ] || marker_enter=-
            if [ "$marker_stored_enter" = "$marker_enter" ]; then
                PERSIST_INHERITED=1
                PERSIST_ENTER=$marker_enter
            else
                # A later start/stop changed the service instance:
                # respect the operator's deliberate stop.
                clear_persistence_restart
            fi
            ;;
        failed)
            # A failed unit is not an obligation to start it.
            clear_persistence_restart
            ;;
        *)
            # deactivating or an unknown state: retain the marker
            # without assuming a restart is still owed.
            ;;
        esac
        ;;
    masked|not-found)
        clear_persistence_restart
        ;;
    *)
        # Unknown load state: retain the marker without inheriting it.
        ;;
    esac
}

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
        inactive)
            reconcile_pending_persistence_restart
            return 0 ;;
        failed) return 0 ;;
        active) [ "$load_state" = loaded ] || return 1 ;;
        *) return 1 ;;
    esac
    active_enter=$(systemctl show -p ActiveEnterTimestamp --value nvidia-persistenced) || return 1
    [ -n "$active_enter" ] || active_enter=-
    # The obligation must be durable before any teardown can strand the daemon.
    record_persistence_restart "$active_enter" || return 1
    PERSIST_ENTER=$active_enter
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
    # An operator can recover and then deliberately stop the daemon while this
    # run is in progress. Recheck the activation instance that authorized the
    # restart obligation before requesting the final start.
    if current_enter=$(systemctl show -p ActiveEnterTimestamp --value nvidia-persistenced 2>/dev/null); then
        [ -n "$current_enter" ] || current_enter=-
        if [ "$current_enter" != "$PERSIST_ENTER" ]; then
            echo "nvidia-persistenced activation changed; respecting the current service state" >&2
            clear_persistence_restart
            return 0
        fi
    else
        echo "cannot verify nvidia-persistenced activation state; not restarting it" >&2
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
    clear_persistence_restart
}

# The failed prepare_remove write and the kernel's quarantine line are not ordered:
# poll the journal for a bounded time before choosing the recovery text.
prepare_remove_quarantined() {
    attempt=0
    while [ "$attempt" -lt 5 ]; do
        if sudo journalctl -k --no-pager --since "$STAMP" 2>/dev/null |
            grep -q 'nvidia_rs: GP107 runtime quarantined'; then
            return 0
        fi
        attempt=$((attempt + 1))
        [ "$attempt" -lt 5 ] && sleep 1
    done
    return 1
}

report_draining_gpu() {
    case "${1:-}" in
        quarantined)
            echo "GP107 $NV_RS_DEV_RELOAD_BDF runtime is quarantined; reboot required before reuse or unload." >&2
            ;;
        unknown)
            echo "GP107 $NV_RS_DEV_RELOAD_BDF runtime state is unknown: prepare_remove failed without a quarantine line in the journal; reboot if the runtime is quarantined, otherwise clear the blocker and retry reload." >&2
            ;;
        *)
            echo "GP107 $NV_RS_DEV_RELOAD_BDF may still be draining. Clear the reported blocker and retry reload to detach and rebind the GPU." >&2
            ;;
    esac
    if [ "$PERSISTED" -ne 0 ] || [ "$PERSIST_INHERITED" -ne 0 ]; then
        echo "Restore nvidia-persistenced after the driver and device nodes are usable again." >&2
    fi
}

report_reload_recovery() {
    alias_state=$1
    pending=${2:-}
    if [ -n "$pending" ]; then
        echo "Confirm removal of $pending has finished before using the saved recovery settings." >&2
    fi
    if [ "$RELOAD_MODESET" -ne 0 ] && { [ -n "$pending" ] || [ ! -e /sys/module/nvidia_rs_modeset ]; }; then
        echo "Use modeset and DRM companion images that match the still-loaded core." >&2
        printf 'Saved modeset arguments%s\n' "$MODESET_ARGS" >&2
        alias_state=display-removed
    fi
    if [ "$RELOAD_DRM" -ne 0 ] && { [ -n "$pending" ] || [ ! -e /sys/module/nvidia_rs_drm ]; }; then
        if [ "$alias_state" != display-removed ]; then
            echo "Use DRM companion images that match the still-loaded core." >&2
        fi
        echo "Restore any missing modeset companion before DRM." >&2
        printf 'Saved DRM arguments%s\n' "$DRM_ARGS" >&2
    fi
    restore_scope_aliases "$alias_state"
    if [ "$GP107_PREPARED" -ne 0 ]; then
        report_draining_gpu
    elif [ "$PERSISTED" -ne 0 ] || [ "$PERSIST_INHERITED" -ne 0 ]; then
        echo "Restore nvidia-persistenced after verifying the GPU binding, display modules and device nodes." >&2
    fi
}

restart_old_persistence() {
    if [ "$GP107_PREPARED" -ne 0 ]; then
        report_draining_gpu
    else
        # Not draining: restart through the guarded restore_persistence path.
        restore_persistence || :
    fi
}

PERSISTED=0
PERSIST_INHERITED=0
PERSIST_ENTER=
GP107_PREPARED=0
SAVED_ALIASES=
SAVED_ALIAS_MOUNTS=
SAVED_GPU_PINS=
ALIAS_RECOVERY=0
PENDING_ALIAS_MOUNTS=
PENDING_GPU_PINS=
TAB=$(printf '\t')
REMOVED_BRIDGES=
if [ -e "$PERSISTENCE_MARKER" ] || [ -L "$PERSISTENCE_MARKER" ]; then
    PENDING_ALIAS_MOUNTS=$(read_persistence_restart_aliases) || {
        echo "cannot read retained device alias records at $PERSISTENCE_MARKER; no reload attempted" >&2
        exit 1
    }
    PENDING_GPU_PINS=$(read_persistence_gpu_pins) || {
        echo "cannot read retained GPU identity records at $PERSISTENCE_MARKER; no reload attempted" >&2
        exit 1
    }
fi
# Replaying another BDF's alias obligation against a replacement module that
# targets a different GPU could publish that GPU and clear the saved record.
if [ -n "$PENDING_ALIAS_MOUNTS" ] && [ "$EFFECTIVE_PCI_TARGET" != "$NV_RS_DEV_RELOAD_BDF" ]; then
    echo "refusing: saved device alias obligations for $NV_RS_DEV_RELOAD_BDF require effective pci_target=$NV_RS_DEV_RELOAD_BDF, not $EFFECTIVE_PCI_TARGET" >&2
    exit 1
fi
reconcile_pending_persistence_restart
if [ -e /sys/module/nvidia_rs ]; then
    BOUND_SNAPSHOT=$(sudo bash tools/bind_dev_nodes.sh --list-bound --mount-identity --gpu-pin) || {
        echo "cannot snapshot device aliases; no reload attempted" >&2
        exit 1
    }
    while IFS=$TAB read -r alias mount_id mount_source gpu_pin; do
        [ -n "$alias" ] || continue
        if [ -z "$mount_id" ] || [ -z "$mount_source" ]; then
            echo "cannot snapshot device aliases; no reload attempted" >&2
            exit 1
        fi
        SAVED_ALIASES="${SAVED_ALIASES:+$SAVED_ALIASES }$alias"
        SAVED_ALIAS_MOUNTS="${SAVED_ALIAS_MOUNTS:+$SAVED_ALIAS_MOUNTS
}$alias=$mount_id$TAB$mount_source"
        if [ -n "${gpu_pin:-}" ]; then
            valid_saved_gpu_pin "$gpu_pin" || {
                echo "cannot snapshot GPU identity for /dev/$alias; no reload attempted" >&2
                exit 1
            }
            SAVED_GPU_PINS="${SAVED_GPU_PINS:+$SAVED_GPU_PINS
}$gpu_pin"
        fi
    done <<EOF
$BOUND_SNAPSHOT
EOF
    merge_pending_aliases
    validate_saved_gpu_identity || exit 1
    validate_saved_gpu_pin_targets || exit 1
    stop_persistence || {
        echo "cannot safely stop nvidia-persistenced; aborting before device teardown" >&2
        exit 1
    }
    H=$(holders)
    if [ -n "$H" ]; then
        echo "these processes hold nvidia_rs nodes; close them first:"
        echo "$H"
        # Nothing was torn down yet: put the service back through the guarded restore path.
        restore_persistence || :
        exit 1
    fi
    if ! selected_binding_matches; then
        echo "refusing: PCI binding changed for $NV_RS_DEV_RELOAD_BDF" >&2
        restart_old_persistence
        exit 1
    fi
    prepare="$selected_device/prepare_remove"
    if [ "$initial_binding" != unbound ] && [ -e "$prepare" ]; then
        if ! printf '1\n' | timeout --kill-after=5s 30s sudo tee "$prepare" >/dev/null 8>&- 9<&-; then
            echo "prepare_remove could not confirm GP107 retirement; aborting before alias or PCI unbind." >&2
            if prepare_remove_quarantined; then
                report_draining_gpu quarantined
            else
                report_draining_gpu unknown
            fi
            exit 1
        fi
        GP107_PREPARED=1
    fi
    # Record the removed-alias obligation before teardown so a GP107 draining
    # failure keeps the recovery set even when no daemon restart was recorded.
    if ! record_alias_recovery; then
        if [ "$GP107_PREPARED" -ne 0 ]; then
            report_draining_gpu
        else
            restart_old_persistence
        fi
        exit 1
    fi
    # The standard-path aliases keep the old inodes across a reload; drop them now and rebind after insmod.
    if ! apply_saved_aliases --unbind; then
        echo "failed to unbind /dev/nvidia* node aliases; aborting reload" >&2
        if [ "$GP107_PREPARED" -ne 0 ]; then
            report_reload_recovery manual
            exit 1
        fi
        if [ -n "$SAVED_ALIASES" ]; then
            apply_saved_aliases --bind || echo "failed to restore saved aliases after unbind failure" >&2
        fi
        restart_old_persistence
        exit 1
    fi
    REPORT_REMOVED_BRIDGES_ON_EXIT=1
    for b in $BRIDGES; do
        rmmod_rc=0
        rmmod_wait "$b" || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            # A user of the bridge (e.g. a stock nvidia-uvm/nvidia-modeset) keeps it loaded.
            if [ "$rmmod_rc" -eq 124 ]; then
                report_reload_recovery manual "$b"
                exit 1
            fi
            restore_removed_bridges
            if [ "$GP107_PREPARED" -ne 0 ]; then
                report_reload_recovery manual
                exit 1
            fi
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            restart_old_persistence
            exit 1
        fi
        REMOVED_BRIDGES="$REMOVED_BRIDGES $b"
    done
    if [ "$RELOAD_DRM" -ne 0 ]; then
        rmmod_rc=0
        rmmod_wait nvidia_rs_drm || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            # A timed-out worker may still unregister devices; do not race it.
            if [ "$rmmod_rc" -eq 124 ]; then
                report_reload_recovery manual nvidia_rs_drm
                exit 1
            fi
            restore_removed_bridges
            if [ "$GP107_PREPARED" -ne 0 ]; then
                report_reload_recovery manual
                exit 1
            fi
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            restart_old_persistence
            exit 1
        fi
    fi
    if [ "$RELOAD_MODESET" -ne 0 ]; then
        rmmod_rc=0
        rmmod_wait nvidia_rs_modeset || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            if [ "$rmmod_rc" -eq 124 ]; then
                report_reload_recovery manual nvidia_rs_modeset
                exit 1
            fi
            if [ "$RELOAD_DRM" -ne 0 ] && [ -e /sys/module/nvidia_rs_modeset ]; then
                if [ -z "$DRM_OLD_SNAP" ]; then
                    echo "nvidia_rs_drm was unloaded and no module file matches the loaded build; load it again by hand" >&2
                else
                    # shellcheck disable=SC2086
                    sudo insmod "$DRM_OLD_SNAP" $DRM_ARGS || echo "failed to restore nvidia_rs_drm from $DRM_OLD_SNAP after nvidia_rs_modeset rmmod failure" >&2
                fi
            fi
            restore_removed_bridges
            if [ "$GP107_PREPARED" -ne 0 ]; then
                report_reload_recovery manual
                exit 1
            fi
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            restart_old_persistence
            exit 1
        fi
    fi
    stop_if_shared "unbind, rmmod or insmod"
    # The selected device's own binding must not be replaced while the display
    # modules are being removed.
    if ! selected_binding_matches; then
        echo "refusing: PCI binding changed for $NV_RS_DEV_RELOAD_BDF" >&2
        report_reload_recovery still-bound
        exit 1
    fi
    if [ "$initial_binding" != unbound ]; then
        ( printf '%s\n' "$NV_RS_DEV_RELOAD_BDF" | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind >/dev/null ) 8>&- 9<&- &
        UNBIND=$!
        i=0
        while kill -0 "$UNBIND" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 1; i=$((i + 1)); done
        if kill -0 "$UNBIND" 2>/dev/null; then
            echo "unbind of $NV_RS_DEV_RELOAD_BDF has not returned after 60 s; not attempting rmmod or insmod."
            echo "Before retrying, confirm the outstanding PCI unbind has finished." >&2
            report_reload_recovery manual
            sudo journalctl -k --no-pager --since "$STAMP" | tail -20
            exit 1
        fi
        if ! wait "$UNBIND" || [ -e "$selected_device" ]; then
            echo "unbind of $NV_RS_DEV_RELOAD_BDF failed; not attempting rmmod or insmod." >&2
            report_reload_recovery manual
            sudo journalctl -k --no-pager --since "$STAMP" | tail -20
            exit 1
        fi
    fi
    stop_if_shared "rmmod or insmod"
    if ! check_binding_scope ""; then
        report_reload_recovery detached
        exit 1
    fi
    rmmod_rc=0
    rmmod_wait nvidia_rs || rmmod_rc=$?
    if [ "$rmmod_rc" -ne 0 ]; then
        # A refused rmmod leaves the old core live, so its bridges can go back.
        if [ "$rmmod_rc" -ne 124 ] && [ "$(cat /sys/module/nvidia_rs/initstate 2>/dev/null)" = live ]; then
            restore_removed_bridges
        fi
        exit 1
    fi
fi
# A retry with the core already unloaded still restores aliases recorded by the
# interrupted reload before the replacement core is loaded.
merge_pending_aliases
validate_saved_gpu_identity || exit 1

# A retry that saw a stop job finish after the module-loaded preflight (or with
# no loaded core) still has to adopt its pending obligation before replacement.
reconcile_pending_persistence_restart
sudo insmod "$KO_SNAP" "$@" || { echo "insmod failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
# A stop recorded by an earlier aborted reload is restored only after this run
# actually reloads the core; a new GP107 draining failure still leaves it for later.
if [ "$PERSIST_INHERITED" -ne 0 ]; then
    PERSISTED=1
    PERSIST_INHERITED=0
fi
# Once the replacement core is loaded, every later exit restores the original
# persistence-service intent, even if display, alias or health checks fail.
RESTORE_PERSIST_ON_EXIT=1
# A bridge is optional: if one fails to load, still bring back the display modules and aliases,
# then report the failure.
BRIDGE_FAILED=
for b in $BRIDGES; do
    sudo insmod "$STAGE_DIR/new/$b.ko" || {
        echo "insmod $(bridge_ko "$b") failed"
        sudo journalctl -k --no-pager --since "$STAMP" | tail -30
        BRIDGE_FAILED="$BRIDGE_FAILED $b"
    }
done
REMOVED_BRIDGES=$BRIDGE_FAILED
if [ "$RELOAD_MODESET" -ne 0 ]; then
    # shellcheck disable=SC2086
    sudo insmod "$MODESET_SNAP" $MODESET_ARGS || { echo "insmod $MODESET_KO failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
fi
if [ "$RELOAD_DRM" -ne 0 ]; then
    # shellcheck disable=SC2086
    sudo insmod "$DRM_SNAP" $DRM_ARGS || { echo "insmod $DRM_KO failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
fi
UDEV_FAILED=0
if ! sudo udevadm settle; then
    echo "udev settle failed" >&2
    UDEV_FAILED=1
fi
# Restore requested aliases before reporting a settle failure.
if [ -n "$SAVED_ALIASES" ]; then
    apply_saved_aliases --bind || { echo "failed to rebind /dev/nvidia* node aliases or clear their completed recovery record" >&2; exit 1; }
fi
sudo journalctl -k --no-pager --since "$STAMP" -g 'nvidia_rs' | grep -v 'TRACE' | tail -40
if [ -e /dev/nvidia-modeset ]; then
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm /dev/nvidia-modeset 2>&1
else
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm 2>&1
fi
# Restore before probing; a failed/timed-out probe must not reopen GPU nodes.
restore_persistence || exit 1
REPORT_REMOVED_BRIDGES_ON_EXIT=0
RESTORE_PERSIST_ON_EXIT=0
[ -z "$BRIDGE_FAILED" ] || { echo "reloaded without:$BRIDGE_FAILED (load them again by hand)" >&2; exit 1; }
[ "$UDEV_FAILED" -eq 0 ] || exit 3
sh tools/dev_health.sh post
