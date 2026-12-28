#!/usr/bin/env bash
# Bind-mount nvidia_rs device nodes onto standard /dev/nvidia* paths so
# unmodified CUDA/NVML userspace tools (nvidia-smi, btop, llama.cpp, PyTorch)
# work system-wide without a per-process mount namespace.
#
# Refuses to run while stock nvidia.ko is loaded (safe for Dual-GPU hosts).
set -euo pipefail

usage() {
    echo "Usage: $0 [--bind|--unbind]"
    echo "       $0 --bind|--unbind --only [ALIAS...]"
    echo "       $0 --bind --only ALIAS [ALIAS...] [--recover] [--restore-caps] [--pin ALIAS=BDF,BINDING,PCI,MINOR]"
    echo "       $0 --unbind --only ALIAS [ALIAS...] [--expect-mount ALIAS=ID<TAB>DEV<SPACE>ROOT]"
    echo "       $0 --list-bound [--only ALIAS...] [--mount-identity] [--gpu-pin] | -h | --help"
    echo "       $0 --check-bind --only ALIAS [ALIAS...] [--pin ALIAS=BDF,BINDING,PCI,MINOR]"
    echo "Default: --bind. --only binds caps only when control or UVM is selected."
    echo "ALIAS: nvidiactl, nvidia-uvm, nvidia-modeset or nvidiaN."
}

alias_source() {
    case "$1" in
        nvidiactl) echo /dev/nvidia-rs-rmapi-ctl ;;
        nvidia-uvm) echo /dev/nvidia-rs-uvm ;;
        nvidia-modeset) echo /dev/nvidia-rs-modeset ;;
        nvidia*)
            [[ "${1#nvidia}" =~ ^(0|[1-9][0-9]*)$ ]] || return 1
            printf '/dev/nvidia-rs-rmapi-gpu%s\n' "${1#nvidia}" ;;
        *) return 1 ;;
    esac
}

MODE="${1---bind}"
case "$MODE" in
    --bind|--unbind) [ "$#" -eq 0 ] || shift ;;
    --list-bound|--check-bind) shift ;;
    -h|--help)
        [ "$#" -eq 1 ] || { usage >&2; exit 2; }
        usage
        exit 0 ;;
    *) usage >&2; exit 2 ;;
esac
SELECTIVE=0
RECOVER=0
RESTORE_CAPS=0
MOUNT_IDENTITY=0
GPU_PIN=0
declare -A SELECTED=()
declare -A EXPECTED_MOUNT=()
declare -A PINNED=()
declare -A PIN_BDF=()
declare -A PIN_BINDING=()
declare -A PIN_PCI=()
declare -A PIN_MINOR=()
# Identities of the destinations published by this run: a later cleanup may only
# remove or unmount its own publication, never another manager's replacement.
declare -A PUBLISHED_MOUNT_ID=()
declare -A PUBLISHED_MOUNT_SOURCE=()
declare -A PUBLISHED_NODE_ID=()

# Kernel mount ID and source identity (filesystem device and root) of the single
# mount at $1. Fails when absent/ambiguous (1) or mountinfo cannot be read (2).
mount_record() {
    [ -r /proc/self/mountinfo ] || return 2
    awk -v dst="$1" '
        $5 == dst { id = $1; src = $3 " " $4; n++ }
        END { if (n != 1) exit 1; printf "%s\t%s\n", id, src }' /proc/self/mountinfo
}

# Check the inputs mount_record needs before any destination is changed, so a
# successful bind can always be recorded for later ownership checks.
mount_record_ready() {
    [ -r /proc/self/mountinfo ] || return 1
    command -v awk >/dev/null 2>&1 || return 1
    awk 'BEGIN { exit 0 }' /proc/self/mountinfo >/dev/null 2>&1 || return 1
}

mount_record_count() {
    [ -r /proc/self/mountinfo ] || return 2
    awk -v dst="$1" '$5 == dst { n++ } END { print n + 0 }' /proc/self/mountinfo
}

# Clean up after mount_record failed on a mount this run just published. A
# mounted destination with a readable mountinfo but no record at it is this
# run's unrecorded bind; an ambiguous or unreadable record means another manager
# may have replaced it, so leave the destination untouched.
cleanup_unrecorded_mount() {
    local dst=$1 created_stub=$2 stub_id=${3:-}
    local state_rc=0 layers
    mountpoint_state "$dst" || state_rc=$?
    if [ "$state_rc" -eq 0 ]; then
        layers=$(mount_record_count "$dst") || return 0
        [ "$layers" -eq 0 ] || return 0
        umount "$dst" || return 0
        state_rc=1
    fi
    if [ "$state_rc" -eq 1 ] && [ "$created_stub" -eq 1 ] && [ -n "$stub_id" ] &&
       [ "$(node_identity "$dst")" = "$stub_id" ]; then
        rm -f "$dst" || true
    fi
}

node_identity() {
    stat -c '%d:%i' -- "$1" 2>/dev/null || true
}
add_pin() {
    local spec=$1 alias rest bdf binding pci minor extra digits
    case "$spec" in *=*) ;; *) return 1 ;; esac
    alias=${spec%%=*}
    rest=${spec#*=}
    [[ "$alias" =~ ^nvidia(0|[1-9][0-9]*)$ ]] || return 1
    IFS=, read -r bdf binding pci minor extra <<<"$rest"
    [ -n "${bdf:-}" ] && [ -n "${binding:-}" ] && [ -n "${pci:-}" ] &&
        [ -n "${minor:-}" ] && [ -z "${extra:-}" ] || return 1
    [[ "$bdf" =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]] || return 1
    [[ "$binding" =~ ^[0-9]+:[0-9]+$ ]] || return 1
    [[ "$pci" =~ ^0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+$ ]] || return 1
    [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]] || return 1
    digits=${alias#nvidia}
    [ "$digits" = "$minor" ] || return 1
    [ -z "${PINNED[$alias]:-}" ] || return 1
    PINNED[$alias]=1
    PIN_BDF[$alias]=$bdf
    PIN_BINDING[$alias]=$binding
    PIN_PCI[$alias]=$pci
    PIN_MINOR[$alias]=$minor
}
while [ "$#" -ne 0 ]; do
    case "$1" in
        --only)
            [ "$SELECTIVE" -eq 0 ] || { usage >&2; exit 2; }
            SELECTIVE=1
            shift
            while [ "$#" -ne 0 ]; do
                case "$1" in --*) break ;; esac
                alias_source "$1" >/dev/null &&
                    [ -z "${SELECTED[$1]:-}" ] || { usage >&2; exit 2; }
                SELECTED["$1"]=1
                shift
            done ;;
        --mount-identity)
            [ "$MODE" = --list-bound ] && [ "$MOUNT_IDENTITY" -eq 0 ] || { usage >&2; exit 2; }
            MOUNT_IDENTITY=1
            shift ;;
        --gpu-pin)
            [ "$MODE" = --list-bound ] && [ "$GPU_PIN" -eq 0 ] || { usage >&2; exit 2; }
            GPU_PIN=1
            shift ;;
        --expect-mount)
            [ "$MODE" = --unbind ] && [ "$#" -ge 2 ] || { usage >&2; exit 2; }
            expect_alias=${2%%=*}
            expect_identity=${2#*=}
            [ "$expect_alias" != "$2" ] && alias_source "$expect_alias" >/dev/null &&
                [ -n "$expect_identity" ] && [ -z "${EXPECTED_MOUNT[$expect_alias]:-}" ] ||
                { usage >&2; exit 2; }
            EXPECTED_MOUNT[$expect_alias]=$expect_identity
            shift 2 ;;
        --recover)
            [ "$MODE" = --bind ] && [ "$RECOVER" -eq 0 ] || { usage >&2; exit 2; }
            RECOVER=1
            shift ;;
        --restore-caps)
            [ "$MODE" = --bind ] && [ "$RESTORE_CAPS" -eq 0 ] || { usage >&2; exit 2; }
            RESTORE_CAPS=1
            shift ;;
        --pin)
            [ "$MODE" = --bind ] || [ "$MODE" = --check-bind ] || { usage >&2; exit 2; }
            [ "$#" -ge 2 ] || { usage >&2; exit 2; }
            add_pin "$2" || { usage >&2; exit 2; }
            shift 2 ;;
        *) usage >&2; exit 2 ;;
    esac
done
if [ "$SELECTIVE" -eq 1 ]; then
    for alias in "${!PINNED[@]}"; do
        [ -n "${SELECTED[$alias]:-}" ] || { usage >&2; exit 2; }
    done
fi
if [ "$MODE" = --list-bound ] && [ "$SELECTIVE" -eq 1 ] && [ "${#SELECTED[@]}" -eq 0 ]; then
    usage >&2
    exit 2
fi
if [ "$GPU_PIN" -eq 1 ] && [ "$MOUNT_IDENTITY" -ne 1 ]; then
    usage >&2
    exit 2
fi
if [ "${#EXPECTED_MOUNT[@]}" -ne 0 ]; then
    [ "$SELECTIVE" -eq 1 ] || { usage >&2; exit 2; }
    for expect_alias in "${!EXPECTED_MOUNT[@]}"; do
        [ -n "${SELECTED[$expect_alias]:-}" ] || { usage >&2; exit 2; }
    done
fi
if [ "$MODE" = --check-bind ] && [ "${#SELECTED[@]}" -eq 0 ]; then
    usage >&2
    exit 2
fi
selected() {
    [ "$SELECTIVE" -eq 0 ] || [ -n "${SELECTED[$1]:-}" ]
}
ALIAS_FAILED=0
record_alias_failure() {
    [ "$SELECTIVE" -eq 1 ] || exit 1
    ALIAS_FAILED=1
}

# A raw rmmod without --unbind lets udev delete our node but leaves the bind mount on the alias. mountinfo then
# shows the alias mount's root as "/<node>//deleted" on the filesystem mounted at /dev. Only that exact source
# (this alias's own nvidia-rs node, deleted) counts as stale; any other mount stays unrelated. More than one
# record at the alias means an overmount: the visible one cannot be told from a hidden one, so none is stale.
stale_alias_mount() {
    [ -r /proc/self/mountinfo ] || return 2
    awk -v dst="$1" -v dir="${1%/*}" -v root="/${2##*/}//deleted" '
        $5 == dir { dev = $3 }
        $5 == dst { mnt = $3 " " $4; n++ }
        END { exit !(n == 1 && dev != "" && mnt == dev " " root) }' /proc/self/mountinfo
}

# Recovery republishes aliases after the installer listed their targets. Only
# this alias's own stale bind of its deleted source node may be replaced; a
# mount installed by another manager after that listing fails closed instead
# of being unmounted.
recovery_owns_mount() {
    local src=$1 dst=$2 stale_rc=0
    [ "$RECOVER" -eq 0 ] && return 0
    stale_alias_mount "$dst" "$src" || stale_rc=$?
    case "$stale_rc" in
        0) return 0 ;;
        1) ;;
        *)
            echo "cannot inspect the mount at $dst; refusing to replace it" >&2
            return 1 ;;
    esac
    echo "refusing $dst: cannot replace a mount that does not belong to this alias" >&2
    return 1
}

# Resolve the registered GPU minor for a pinned alias. install.sh's
# registered_minor() uses the same procfs page first and falls back to RMAPI
# CARD_INFO; the copy stays local because this helper is installed standalone as
# /usr/local/sbin/nvdriver-bind-dev-nodes without install.sh.
gpu_registered_minor() {
    local bdf=$1 info=/proc/driver/nvidia/gpus/$1/information minor helper
    if [ -r "$info" ]; then
        minor=$(awk '/^Device Minor:[[:space:]]/ { print $3 }' "$info" 2>/dev/null || true)
        if [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]]; then
            printf '%s\n' "$minor"
            return 0
        fi
    fi
    helper=$(dirname -- "${BASH_SOURCE[0]}")/nvdriver_gpu_minor.py
    if [ ! -r "$helper" ]; then
        return 1
    fi
    if [ -r /dev/nvidia-rs-rmapi-ctl ] && [ -w /dev/nvidia-rs-rmapi-ctl ]; then
        minor=$(timeout -k 1 5 python3 "$helper" "$bdf" 2>/dev/null) || return 1
    else
        minor=$(timeout -k 1 5 sudo -- /usr/bin/python3 -I -B "$helper" "$bdf" 2>/dev/null) || return 1
    fi
    [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]] || return 1
    printf '%s\n' "$minor"
}

gpu_pci_identity() {
    local bdf=$1 dir=/sys/bus/pci/devices/$1
    local vendor device subsystem_vendor subsystem_device
    [ -r "$dir/vendor" ] && [ -r "$dir/device" ] &&
        [ -r "$dir/subsystem_vendor" ] && [ -r "$dir/subsystem_device" ] || return 1
    vendor=$(<"$dir/vendor") || return 1
    device=$(<"$dir/device") || return 1
    subsystem_vendor=$(<"$dir/subsystem_vendor") || return 1
    subsystem_device=$(<"$dir/subsystem_device") || return 1
    printf '%s:%s:%s:%s\n' "$vendor" "$device" "$subsystem_vendor" "$subsystem_device"
}

# Snapshot the GPU alias as a pin for the currently bound device, so recovery can
# require the same GPU identity and minor before republishing the alias.
gpu_alias_pin_from_bound() {
    local alias=$1 minor=${1#nvidia} candidate bdf= match= minor_read binding pci
    for candidate in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ -e "$candidate" ] || continue
        bdf=${candidate##*/}
        minor_read=$(gpu_registered_minor "$bdf" 2>/dev/null) || continue
        [ "$minor_read" = "$minor" ] || continue
        if [ -n "$match" ]; then
            echo "cannot snapshot $alias: multiple GPUs own minor $minor" >&2
            return 1
        fi
        match=$bdf
    done
    if [ -z "$match" ]; then
        echo "cannot snapshot $alias: no bound GPU owns minor $minor" >&2
        return 1
    fi
    binding=$(stat -c '%d:%i' -- "/sys/bus/pci/drivers/nvidia_rs/$match" 2>/dev/null) || binding=
    if ! [[ "$binding" =~ ^[0-9]+:[0-9]+$ ]]; then
        echo "cannot snapshot $alias: cannot identify the PCI binding at $match" >&2
        return 1
    fi
    pci=$(gpu_pci_identity "$match") || {
        echo "cannot snapshot $alias: cannot read the PCI device at $match" >&2
        return 1
    }
    printf '%s=%s,%s,%s,%s\n' "$alias" "$match" "$binding" "$pci" "$minor"
}

# Checks a GPU alias's pinned driver-link identity and PCI attributes.
gpu_alias_identity_matches() {
    local alias=$1
    local bdf=${PIN_BDF[$alias]}
    local link=/sys/bus/pci/drivers/nvidia_rs/$bdf
    local binding pci
    if [ ! -e "$link" ]; then
        echo "refusing $alias: no PCI binding at $bdf" >&2
        return 1
    fi
    binding=$(stat -c '%d:%i' -- "$link" 2>/dev/null) || binding=
    if [ "$binding" != "${PIN_BINDING[$alias]}" ]; then
        echo "refusing $alias: PCI binding at $bdf changed since the rollback snapshot" >&2
        return 1
    fi
    if ! pci=$(gpu_pci_identity "$bdf"); then
        echo "refusing $alias: cannot read the PCI device at $bdf" >&2
        return 1
    fi
    if [ "$pci" != "${PIN_PCI[$alias]}" ]; then
        echo "refusing $alias: PCI device at $bdf changed since the rollback snapshot" >&2
        return 1
    fi
    return 0
}

# Refuses to publish a GPU alias whose pinned PCI binding, PCI device identity,
# registered minor or character device no longer belongs to the snapshotted GPU
# instance. install.sh preflight and rollback supply a pin for every GPU alias
# they verify or republish.
gpu_alias_pin_matches() {
    local alias=$1
    [ -n "${PINNED[$alias]:-}" ] || return 0
    local bdf=${PIN_BDF[$alias]} minor=${PIN_MINOR[$alias]}
    local node misc_dev minor_read major minor_num expected actual
    gpu_alias_identity_matches "$alias" || return 1
    if ! minor_read=$(gpu_registered_minor "$bdf"); then
        echo "refusing $alias: cannot verify the GPU minor of $bdf" >&2
        return 1
    fi
    if [ "$minor_read" != "$minor" ]; then
        echo "refusing $alias: PCI device at $bdf no longer owns GPU minor $minor" >&2
        return 1
    fi
    node=/dev/nvidia-rs-rmapi-gpu$minor
    misc_dev=/sys/class/misc/nvidia-rs-rmapi-gpu$minor/dev
    if [ ! -c "$node" ] || [ ! -r "$misc_dev" ]; then
        echo "refusing $alias: cannot verify /dev/nvidia-rs-rmapi-gpu$minor" >&2
        return 1
    fi
    IFS=: read -r major minor_num < "$misc_dev" || major= minor_num=
    if ! [[ "${major:-}" =~ ^[0-9]+$ && "${minor_num:-}" =~ ^[0-9]+$ ]]; then
        echo "refusing $alias: cannot parse $misc_dev" >&2
        return 1
    fi
    expected=$(printf '%x:%x' "$((10#$major))" "$((10#$minor_num))")
    actual=$(stat -Lc '%t:%T' -- "$node" 2>/dev/null) || actual=
    if [ "$actual" != "$expected" ]; then
        echo "refusing $alias: /dev/nvidia-rs-rmapi-gpu$minor does not match its device node" >&2
        return 1
    fi
    # The RMAPI fallback can run for seconds before the device node is read:
    # recheck the pinned binding and PCI identity so a successor that took over
    # the address mid-check cannot pass on its own node.
    gpu_alias_identity_matches "$alias" || return 1
    return 0
}

# Classify mountpoint -q for an existing destination: 0 mounted, 1 confirmed
# unmounted, 2 inspection failed. Refusing on inspection failure keeps recovery
# from stacking a new bind over a mount whose ownership could not be established.
mountpoint_state() {
    local rc=0
    mountpoint -q "$1" 2>/dev/null || rc=$?
    case "$rc" in
    0) return 0 ;;
    32) return 1 ;;
    *) return 2 ;;
    esac
}

bind_one() {
    local src="$1"
    local dst="$2"
    [ -c "$src" ] || return "$SELECTIVE"
    if ! mount_record_ready; then
        echo "cannot inspect the mount state at $dst; refusing to publish it" >&2
        return 1
    fi
    local src_dev mnt_id src_identity record mountpoint_rc layers
    src_dev=$(stat -Lc '%t:%T' "$src") || return 1
    if [ -L "$dst" ]; then
        # Always replace symlinks with real bind mounts: nvidia-ctk cdi generate skips symlinks (#158).
        rm -f "$dst" || return 1
    fi
    if [ -e "$dst" ] || [ -L "$dst" ]; then
        mountpoint_state "$dst"; mountpoint_rc=$?
        case "$mountpoint_rc" in
        0)
            local dst_dev
            dst_dev=$(stat -Lc '%t:%T' "$dst" 2>/dev/null || true)
            # A mount with the source's device number still opens the live device, stale or not: keep it rather
            # than unmount it and risk leaving the alias offline if the new bind fails.
            if [ "$dst_dev" = "$src_dev" ]; then
                # This run did not create the matching mount, so it does not own cleanup.
                return 0
            fi
            if ! layers=$(mount_record_count "$dst"); then
                echo "cannot inspect mount layers at $dst" >&2
                return 1
            fi
            if [ "$layers" -gt 1 ]; then
                echo "refusing stacked mounts at $dst" >&2
                return 1
            fi
            if [ "$layers" -ne 1 ]; then
                echo "cannot verify mount at $dst" >&2
                return 1
            fi
            recovery_owns_mount "$src" "$dst" || return 1
            umount "$dst" || return 1
            ;;
        1) ;;
        *)
            echo "cannot inspect the mount at $dst; refusing to replace it" >&2
            return 1
            ;;
        esac
    fi
    local created_stub=0 created_stub_id=
    if [ ! -e "$dst" ]; then
        touch "$dst" || return 1
        created_stub=1
        created_stub_id=$(node_identity "$dst")
    fi
    if ! mount --bind "$src" "$dst"; then
        if [ "$created_stub" -eq 1 ]; then
            rm -f "$dst"
        fi
        return 1
    fi
    if ! record=$(mount_record "$dst"); then
        echo "cannot inspect the mount published at $dst" >&2
        cleanup_unrecorded_mount "$dst" "$created_stub" "$created_stub_id"
        return 1
    fi
    IFS=$'\t' read -r mnt_id src_identity <<<"$record"
    PUBLISHED_MOUNT_ID[$dst]=$mnt_id
    PUBLISHED_MOUNT_SOURCE[$dst]=$src_identity
}

# Stock nvidia.ko is loaded. nvidia_rs presents /sys/module/nvidia as a symlink to itself whenever it owns
# the major-195 nodes (standard or compat_chardev_major registration), so a symlink is not stock.
stock_nvidia_loaded() {
    [ -d /sys/module/nvidia ] && [ ! -L /sys/module/nvidia ]
}

# Stock nvidia-modeset.ko is loaded (not nvidia_rs_modeset's /sys/module/nvidia_modeset compat symlink).
stock_nvidia_modeset_loaded() {
    [ -d /sys/module/nvidia_modeset ] && [ ! /sys/module/nvidia_modeset -ef /sys/module/nvidia_rs_modeset ]
}

DEVFILE_UID=0
DEVFILE_GID=0
DEVFILE_MODE_OCT="0600"
DEVFILE_POLICY_PRESENT=0
DEVFILE_POLICY_LOADED=0

is_u32_dec() {
    local v="$1"
    local LC_ALL=C
    [[ "$v" =~ ^[0-9]+$ ]] || return 1
    v="${v#"${v%%[!0]*}"}"
    [ -n "$v" ] || return 0
    [ "${#v}" -lt 10 ] && return 0
    [ "${#v}" -eq 10 ] && [[ ! "$v" > "4294967295" ]]
}

ensure_devnode_policy_loaded() {
    if [ "$DEVFILE_POLICY_LOADED" -eq 1 ]; then
        return 0
    fi
    local params="/proc/driver/nvidia/params"
    local uid="" gid="" mode_dec="" key val
    DEVFILE_UID=0
    DEVFILE_GID=0
    DEVFILE_MODE_OCT="0600"
    DEVFILE_POLICY_PRESENT=0
    if [ ! -e "$params" ]; then
        DEVFILE_POLICY_LOADED=1
        return 0
    fi
    if [ ! -r "$params" ]; then
        echo "ABORT: cannot read ${params} for device-file policy." >&2
        return 1
    fi
    while IFS=: read -r key val; do
        val="${val#"${val%%[![:space:]]*}"}"
        val="${val%"${val##*[![:space:]]}"}"
        case "$key" in
            DeviceFileUID)  uid="$val" ;;
            DeviceFileGID)  gid="$val" ;;
            DeviceFileMode) mode_dec="$val" ;;
        esac
    done < "$params"
    # Reject invalid values and the (uid_t)/(gid_t)-1 sentinel (4294967295) that GNU chown rejects.
    if ! is_u32_dec "$uid" || ! is_u32_dec "$gid" || ! is_u32_dec "$mode_dec" \
        || [ "$(( 10#$uid ))" -eq 4294967295 ] || [ "$(( 10#$gid ))" -eq 4294967295 ]; then
        echo "ABORT: incomplete or invalid DeviceFile policy in ${params}." >&2
        return 1
    fi
    DEVFILE_UID="$(( 10#$uid ))"
    DEVFILE_GID="$(( 10#$gid ))"
    # Match kernel nv_rs_devnode_initial_mode masking: keep only rw bits (0666).
    DEVFILE_MODE_OCT=$(printf '%04o' "$(( 10#$mode_dec & 0666 ))")
    DEVFILE_POLICY_PRESENT=1
    DEVFILE_POLICY_LOADED=1
}

# Applies the loaded policy to a major-195 node freshly created via `mknod -m 0000`.
# Matches kernel-open/nvidia/procfs_params.h (nv_rs_devnode_initial_mode): when procfs params
# are absent or DeviceFileMode=0 (udev-only provisioning), keep root-only 0:0/0600 rather than
# widening to 0666, and warn because mknod does not emit a kernel device-add uevent.
apply_devnode_policy_new() {
    local dst="$1"
    local target_uid="$DEVFILE_UID"
    local target_gid="$DEVFILE_GID"
    local target_mode="$DEVFILE_MODE_OCT"
    [ ! -L "$dst" ] || return 1
    if [ "$DEVFILE_POLICY_PRESENT" -eq 0 ] || [ "$target_mode" = "0000" ]; then
        target_uid=0
        target_gid=0
        target_mode="0600"
        echo "NOTE: DeviceFile policy absent or mode=0; created ${dst} at 0:0/0600 (manual/udev provisioning required for non-root access)." >&2
    fi
    # Explicit || return 1 keeps fail-closed semantics even when called via || record_alias_failure.
    chown --no-dereference "${target_uid}:${target_gid}" "$dst" || return 1
    chmod "$target_mode" "$dst" || return 1
}

# Ensures a major-195 char device exists at $1 with minor $2.
# Pre-existing matching major-195 nodes (e.g. created by compat_chardev_major + udev or an
# earlier bind) are preserved untouched so administrator/udev permissions are never widened or
# interrupted in place.
ensure_major195_node() {
    local dst="$1"
    local minor="$2"
    local hex_minor src mountpoint_rc
    hex_minor=$(printf '%x' "$minor")
    if [ ! -L "$dst" ] && [ -c "$dst" ] && [ "$(stat -Lc '%t:%T' "$dst" 2>/dev/null || true)" = "c3:${hex_minor}" ]; then
        # Pre-existing matching node: preserve it without claiming cleanup ownership.
        return 0
    fi
    ensure_devnode_policy_loaded || return 1
    if [ -e "$dst" ] || [ -L "$dst" ]; then
        mountpoint_state "$dst"; mountpoint_rc=$?
        case "$mountpoint_rc" in
        0)
            src=$(alias_source "${dst##*/}") || return 1
            recovery_owns_mount "$src" "$dst" || return 1
            umount "$dst" || return 1
            ;;
        1) ;;
        *)
            echo "cannot inspect the mount at $dst; refusing to replace it" >&2
            return 1
            ;;
        esac
    fi
    rm -f "$dst" || return 1
    mknod -m 0000 "$dst" c 195 "$minor" || return 1
    PUBLISHED_NODE_ID[$dst]=$(node_identity "$dst")
    if ! apply_devnode_policy_new "$dst"; then
        if [ -n "${PUBLISHED_NODE_ID[$dst]:-}" ] &&
           [ "$(node_identity "$dst")" = "${PUBLISHED_NODE_ID[$dst]}" ]; then
            rm -f "$dst" || true
        fi
        return 1
    fi
}

unbind_one() {
    local dst="$1"
    if mountpoint -q "$dst" 2>/dev/null; then
        umount "$dst" || return 1
    fi
    # Clean up empty regular-file stub created by bind_one even if already unmounted
    # (never delete real char device nodes, symlinks, or non-empty files).
    if [ ! -L "$dst" ] && [ -f "$dst" ] && [ ! -s "$dst" ]; then
        rm -f "$dst" || return 1
    fi
}

caps_alias_still_active() {
    local p="$1"
    if [ -e "$p" ] || [ -L "$p" ]; then
        local rc=0
        mountpoint --nofollow -q -- "$p" 2>/dev/null || rc=$?
        if [ "$rc" -ne 32 ]; then
            return 0
        fi
        if [ -c "$p" ]; then
            return 0
        fi
    fi
    return 1
}

verify_published_gpu_alias() {
    local alias=$1 dst=/dev/$1 kind=${2:-mount} minor hex_minor recorded recorded_src current current_src record
    [ -n "${PINNED[$alias]:-}" ] || return 0
    gpu_alias_identity_matches "$alias" && return 0
    if [ "$kind" = native ]; then
        minor=${PIN_MINOR[$alias]}
        hex_minor=$(printf '%x' "$minor")
        recorded=${PUBLISHED_NODE_ID[$dst]:-}
        current=$(node_identity "$dst")
        if [ -n "$recorded" ] && [ "$current" = "$recorded" ] &&
           [ ! -L "$dst" ] && [ -c "$dst" ] &&
           [ "$(stat -Lc '%t:%T' "$dst" 2>/dev/null || true)" = "c3:${hex_minor}" ]; then
            if ! rm -f "$dst"; then
                echo "could not remove $dst after its PCI binding changed" >&2
            fi
        else
            echo "refusing to remove $dst after its PCI binding changed: the published device node was replaced" >&2
        fi
    else
        recorded=${PUBLISHED_MOUNT_ID[$dst]:-}
        recorded_src=${PUBLISHED_MOUNT_SOURCE[$dst]:-}
        current= current_src= record=
        if [ -n "$recorded" ] && [ -n "$recorded_src" ] && mountpoint -q "$dst" 2>/dev/null; then
            if record=$(mount_record "$dst" 2>/dev/null); then
                IFS=$'\t' read -r current current_src <<<"$record"
            fi
        fi
        if [ -n "$recorded" ] && [ -n "$recorded_src" ] &&
           [ "$current" = "$recorded" ] && [ "$current_src" = "$recorded_src" ]; then
            if ! unbind_one "$dst"; then
                echo "could not unmount $dst after its PCI binding changed" >&2
            fi
        else
            echo "refusing to unmount $dst after its PCI binding changed: the published mount was replaced" >&2
        fi
    fi
    return 1
}

case "$MODE" in
    --list-bound)
        for dst in /dev/nvidiactl /dev/nvidia-uvm /dev/nvidia-modeset /dev/nvidia[0-9]*; do
            alias=${dst##*/}
            selected "$alias" || continue
            src=$(alias_source "$alias") || continue
            [ -e "$dst" ] || [ -L "$dst" ] || continue
            if mountpoint --nofollow -q -- "$dst" 2>/dev/null; then
                if [ -L "$dst" ] || [ -L "$src" ] || [ ! -c "$src" ] || [ ! "$dst" -ef "$src" ]; then
                    stale_rc=0
                    stale_alias_mount "$dst" "$src" || stale_rc=$?
                    if [ "$stale_rc" -gt 1 ]; then
                        echo "cannot inspect mount at $dst" >&2
                        exit 1
                    fi
                    if [ "$stale_rc" -ne 0 ]; then
                        echo "refusing unrelated mount at $dst" >&2
                        exit 1
                    fi
                fi
                if ! layers=$(awk -v "target=$dst" '$5 == target { count++ } END { print count + 0 }' /proc/self/mountinfo); then
                    echo "cannot inspect mount layers at $dst" >&2
                    exit 1
                fi
                if [ "$layers" -gt 1 ]; then
                    echo "refusing stacked mounts at $dst" >&2
                    exit 1
                fi
                if [ "$layers" -ne 1 ]; then
                    echo "cannot verify mount at $dst" >&2
                    exit 1
                fi
                if [ "$MOUNT_IDENTITY" -eq 1 ]; then
                    if ! record=$(mount_record "$dst"); then
                        echo "cannot verify mount identity at $dst" >&2
                        exit 1
                    fi
                    IFS=$'\t' read -r mount_id mount_source <<<"$record"
                    if [ "$GPU_PIN" -eq 1 ]; then
                        case "$alias" in
                            nvidia[0-9]*)
                                gpu_pin=$(gpu_alias_pin_from_bound "$alias") || {
                                    echo "cannot snapshot GPU identity for $alias" >&2
                                    exit 1
                                }
                                printf '%s\t%s\t%s\t%s\n' "$alias" "$mount_id" "$mount_source" "$gpu_pin" ;;
                            *)
                                printf '%s\t%s\t%s\n' "$alias" "$mount_id" "$mount_source" ;;
                        esac
                    else
                        printf '%s\t%s\t%s\n' "$alias" "$mount_id" "$mount_source"
                    fi
                else
                    printf '%s\n' "$alias"
                fi
            else
                rc=$?
                [ "$rc" -eq 32 ] || { echo "cannot inspect $dst (mountpoint exit $rc)" >&2; exit 1; }
            fi
        done
        exit 0 ;;
    --bind|--check-bind)
        # A bind-mount made inside a container/unshare mount namespace is invisible to the host: nvidia-smi
        # still enumerates, but cuInit then fails with NO_DEVICE (#367). Refuse unless explicitly overridden.
        # PID 1 of a container with its own PID namespace shares the container's mount namespace, so the
        # namespace comparison alone misses that case; the container markers cover it.
        if [ "${NV_RS_BIND_ALLOW_NONHOST_NS:-0}" != 1 ] \
            && { [ -e /.dockerenv ] || [ -e /run/.containerenv ] \
                || { [ -e /proc/1/ns/mnt ] && [ -e /proc/self/ns/mnt ] \
                    && [ ! /proc/1/ns/mnt -ef /proc/self/ns/mnt ]; }; }; then
            echo "ABORT: not in the host mount namespace (container marker present or mount namespace differs from PID 1); bind mounts would not reach host processes. Run on the host, or set NV_RS_BIND_ALLOW_NONHOST_NS=1 to bind for this namespace only." >&2
            exit 1
        fi
        if stock_nvidia_loaded \
            || { [ -d /sys/module/nvidia_uvm ] && [ ! /sys/module/nvidia_uvm -ef /sys/module/nvidia_rs ]; } \
            || [ -d /sys/module/nvidia_drm ]; then
            echo "ABORT: stock NVIDIA kernel module (nvidia/nvidia_uvm/nvidia_drm) is loaded; refusing to overwrite /dev/nvidia*." >&2
            exit 1
        fi
        if [ "$SELECTIVE" -eq 1 ]; then
            for alias in "${!SELECTED[@]}"; do
                src=$(alias_source "$alias")
                if [ ! -c "$src" ] || { [ "$alias" = nvidia-modeset ] && stock_nvidia_modeset_loaded; }; then
                    if [[ "$alias" =~ ^nvidia[0-9]+$ ]] && [ -n "${PINNED[$alias]:-}" ]; then
                        # A changed minor removes the saved source node before the
                        # publication loop runs: report the identity mismatch here.
                        if ! gpu_alias_pin_matches "$alias"; then
                            echo "cannot restore selected alias $alias from $src" >&2
                            ALIAS_FAILED=1
                            unset "SELECTED[$alias]"
                            continue
                        fi
                    fi
                    echo "cannot restore selected alias $alias from $src" >&2
                    ALIAS_FAILED=1
                    unset "SELECTED[$alias]"
                fi
            done
        fi
        if [ "$MODE" = --check-bind ]; then
            # Preflight runs the same pin/identity check rollback uses before
            # install.sh removes any device alias.
            for alias in "${!PINNED[@]}"; do
                if ! gpu_alias_pin_matches "$alias"; then
                    ALIAS_FAILED=1
                fi
            done
            exit "$ALIAS_FAILED"
        fi
        if [ "$SELECTIVE" -eq 0 ] && [ ! -c /dev/nvidia-rs-rmapi-ctl ]; then
            echo "ABORT: /dev/nvidia-rs-rmapi-ctl not found (is nvidia_rs loaded?)." >&2
            exit 1
        fi
        # When nvidia_rs registered major 195 directly (stock nvidia.ko unloaded),
        # /dev/nvidiactl (195:255) and /dev/nvidia0 (195:0) already route to nvidia_rs;
        # do not shadow them with misc (major 10) nodes because libnvidia-ml checks major==195.
        if selected nvidiactl && grep -qE '^\s*195\s+(nvidia-ctl|nvidiactl)$' /proc/devices 2>/dev/null; then
            ensure_major195_node /dev/nvidiactl 255 || record_alias_failure
        elif selected nvidiactl; then
            bind_one /dev/nvidia-rs-rmapi-ctl /dev/nvidiactl || record_alias_failure
        fi
        # Enumerate requested GPU sources even if one disappears after preflight.
        gpu_sources=(/dev/nvidia-rs-rmapi-gpu[0-9]*)
        if [ "$SELECTIVE" -eq 1 ]; then
            gpu_sources=()
            for alias in "${!SELECTED[@]}"; do
                case "$alias" in nvidia[0-9]*) gpu_sources+=("$(alias_source "$alias")") ;; esac
            done
        fi
        if grep -qE '^\s*195\s+(nvidia-ctl|nvidiactl)$' /proc/devices 2>/dev/null &&
           grep -qE '^\s*195\s+(nvidia-gpu|nvidia)$' /proc/devices 2>/dev/null; then
            for src in "${gpu_sources[@]}"; do
                if [ ! -c "$src" ]; then
                    [ "$SELECTIVE" -eq 0 ] || record_alias_failure
                    continue
                fi
                idx="${src#/dev/nvidia-rs-rmapi-gpu}"
                selected "nvidia${idx}" || continue
                if ! gpu_alias_pin_matches "nvidia${idx}"; then
                    record_alias_failure
                    continue
                fi
                if ! ensure_major195_node "/dev/nvidia${idx}" "$idx"; then
                    record_alias_failure
                    continue
                fi
                if ! verify_published_gpu_alias "nvidia${idx}" native; then
                    record_alias_failure
                fi
            done
        else
            for src in "${gpu_sources[@]}"; do
                if [ ! -c "$src" ]; then
                    [ "$SELECTIVE" -eq 0 ] || record_alias_failure
                    continue
                fi
                idx="${src#/dev/nvidia-rs-rmapi-gpu}"
                selected "nvidia${idx}" || continue
                if ! gpu_alias_pin_matches "nvidia${idx}"; then
                    record_alias_failure
                    continue
                fi
                if ! bind_one "$src" "/dev/nvidia${idx}"; then
                    record_alias_failure
                    continue
                fi
                if ! verify_published_gpu_alias "nvidia${idx}"; then
                    record_alias_failure
                fi
            done
        fi
        if selected nvidia-uvm; then
            bind_one /dev/nvidia-rs-uvm /dev/nvidia-uvm || record_alias_failure
        fi
        if selected nvidia-modeset; then
            if [ -c /dev/nvidia-rs-modeset ] && ! stock_nvidia_modeset_loaded; then
                bind_one /dev/nvidia-rs-modeset /dev/nvidia-modeset || record_alias_failure
            elif [ "$SELECTIVE" -eq 1 ]; then
                record_alias_failure
            fi
        fi
        caps_major=$(awk '/^Character devices:/{c=1;next} /^Block devices:/{c=0} c && $2 == "nvidia-caps" { print $1; exit }' /proc/devices 2>/dev/null || true)
        if [ "$RESTORE_CAPS" -eq 1 ] && [ -z "$caps_major" ] && { selected nvidiactl || selected nvidia-uvm; }; then
            echo "cannot restore capability nodes: nvidia-caps is not registered" >&2
            record_alias_failure
        fi
        # Alias-only recovery replays the saved device aliases and must not
        # create or replace capability nodes: a missing node the administrator
        # left absent stays absent, and an existing one keeps its mode. An
        # explicit --restore-caps request (a reload that removed the nodes)
        # recreates only the missing nodes and keeps existing modes.
        if { [ "$RECOVER" -eq 0 ] || [ "$RESTORE_CAPS" -eq 1 ]; } && [ -n "$caps_major" ] && { selected nvidiactl || selected nvidia-uvm; }; then
            mkdir -p -m 755 /dev/nvidia-caps
            for minor in 1 2 4323; do
                cap_node="/dev/nvidia-caps/nvidia-cap${minor}"
                # Match stock os.c (OS_RUGO for mig/monitor, OS_RUSR for mig/config and
                # fabric-imex-mgmt) and kernel-open/nvidia/rmapi_node.c nv_rs_proc_cap_show.
                if [ "$minor" -eq 2 ]; then
                    cap_mode=444
                else
                    cap_mode=400
                fi
                if [ -L "$cap_node" ] || { [ -e "$cap_node" ] && [ ! -c "$cap_node" ]; }; then
                    rm -f "$cap_node"
                fi
                if [ -c "$cap_node" ]; then
                    cur_dev=$(stat -Lc '%t:%T' "$cap_node" 2>/dev/null || true)
                    want_dev=$(printf '%x:%x' "$caps_major" "$minor")
                    if [ "$cur_dev" != "$want_dev" ]; then
                        rm -f "$cap_node"
                    fi
                fi
                if [ ! -c "$cap_node" ]; then
                    mknod -m "$cap_mode" "$cap_node" c "$caps_major" "$minor"
                    chmod "$cap_mode" "$cap_node"
                elif [ "$RECOVER" -eq 0 ]; then
                    chmod "$cap_mode" "$cap_node"
                fi
            done
        fi
        ;;
    --unbind)
        for dst in /dev/nvidiactl /dev/nvidia-uvm /dev/nvidia-modeset /dev/nvidia[0-9]*; do
            # A shell glob also matches suffixes such as nvidia0-backup.
            case "${dst##*/}" in
                nvidiactl|nvidia-uvm|nvidia-modeset|nvidia0) ;;
                nvidia[1-9]*)
                    case "${dst##*/nvidia}" in *[!0-9]*) continue ;; esac
                    ;;
                *) continue ;;
            esac
            [ -e "$dst" ] || continue
            alias=${dst##*/}
            selected "$alias" || continue
            expected=${EXPECTED_MOUNT[$alias]:-}
            if [ -n "$expected" ]; then
                mount_rc=0
                mountpoint_state "$dst" || mount_rc=$?
                case "$mount_rc" in
                0)
                    if ! record=$(mount_record "$dst"); then
                        echo "cannot verify the mount at $dst matches the snapshot; refusing to unmount it" >&2
                        exit 1
                    fi
                    if [ "$record" != "$expected" ]; then
                        echo "refusing to unmount $dst: the mount was replaced after the snapshot" >&2
                        exit 1
                    fi
                    ;;
                1)
                    # The snapshotted mount is already gone; skip the unmount so a
                    # different manager's state at this path stays untouched.
                    continue
                    ;;
                *)
                    echo "cannot inspect the mount at $dst; refusing to unmount it" >&2
                    exit 1
                    ;;
                esac
            fi
            # Do not remove further aliases or caps after a teardown failure.
            unbind_one "$dst" || exit 1
        done
        should_clean_caps=0
        if [ "$SELECTIVE" -eq 0 ]; then
            should_clean_caps=1
        elif { selected nvidiactl || selected nvidia-uvm; } \
            && ! caps_alias_still_active /dev/nvidiactl \
            && ! caps_alias_still_active /dev/nvidia-uvm; then
            should_clean_caps=1
        fi
        if [ "$should_clean_caps" -eq 1 ] && ! stock_nvidia_loaded && [ -d /dev/nvidia-caps ]; then
            for cap_node in /dev/nvidia-caps/nvidia-cap1 /dev/nvidia-caps/nvidia-cap2 /dev/nvidia-caps/nvidia-cap4323; do
                [ -c "$cap_node" ] && rm -f "$cap_node"
            done
            rmdir /dev/nvidia-caps 2>/dev/null || true
        fi
        ;;
esac
exit "$ALIAS_FAILED"
