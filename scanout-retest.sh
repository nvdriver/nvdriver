#!/usr/bin/env bash
# scanout-retest.sh - prove real scanout on the nvidia_rs clean-room driver.
#
# One gate: a libdrm atomic modeset, page flips and a clean teardown through
# tools/kms-scanout.c on the DRM card that nvidia_rs owns, followed by the
# hand-back to the stock driver. Everything the driver needs is loaded and
# unloaded here; nothing else runs under the test, so the result is about the
# kernel side only.
#
# The script takes over the only GPU, so it runs as root and re-execs itself
# detached (setsid/nohup) whenever it starts from a live terminal or a
# Wayland/X session; taking the GPU over kills that session. It always restores
# the stock driver through a trap, whatever the outcome. Set NVDRIVER_NO_DETACH=1
# to keep it in the foreground (e.g. when already running under setsid).
#
# Two directories are used on purpose, because the helper binaries run as root:
#   work directory    root-only (/run/nvdriver-scanout): the compiled helpers,
#                     every log the script writes as root, and the recovery
#                     record live here, so no account but root can replace what
#                     root executes or redirect what root writes
#   report directory  readable by the invoking user (it holds the evidence); the
#                     logs are copied into it at the end, and a copy never
#                     follows a path the invoking user controls

set -uo pipefail

ORIG_ARGS=("$@")

PROG=${0##*/}
REPO_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
TOOLS_DIR=$REPO_DIR/tools

# Reports must land in the invoking user's home, not /root: sudo sets HOME=/root,
# which silently buried earlier runs under /root.
if [[ -z ${NV_RS_SCANOUT_DIR:-} ]]; then
    SCRATCH_HOME=$HOME
    if [[ -n ${SUDO_USER:-} && $SUDO_USER != root ]]; then
        SCRATCH_HOME=$(getent passwd "$SUDO_USER" | cut -d: -f6) || SCRATCH_HOME=
        [[ -n $SCRATCH_HOME ]] || SCRATCH_HOME=$HOME
    fi
    SCRATCH_DIR=$SCRATCH_HOME/opencode/scratch/nvdriver-scanout
else
    SCRATCH_DIR=$NV_RS_SCANOUT_DIR
fi
# The helper binaries are compiled here and executed as root, so this must be a
# filesystem that allows execution: /run is mounted noexec on a stock Gentoo
# tmpfs, which turned the helper into "Permission denied" mid-run.
WORK_DIR=${NV_RS_SCANOUT_WORK:-/var/lib/nvdriver-scanout}

CARD=${CARD:-}
# The nvdriver DRM card is not necessarily card0: if the stock stack was still
# loaded when nvidia_rs_drm registered, nvdriver lands on card1 and
# /dev/dri/card0 belongs to the stock driver. Only a node whose driver symlink
# resolves to nvidia_rs is accepted; anything else is reported, never guessed.
find_card() {
    local d drv
    for d in /sys/class/drm/card[0-9]*; do
        [[ -e $d/device/driver ]] || continue
        drv=$(basename "$(readlink -f "$d/device/driver" 2>/dev/null)" 2>/dev/null) || continue
        [[ $drv == nvidia_rs ]] || continue
        printf '/dev/dri/%s\n' "$(basename "$d")"
        return 0
    done
    return 1
}

# Every DRM card and the driver that owns it, for the failure message only.
cards_desc() {
    local d drv out=()
    for d in /sys/class/drm/card[0-9]*; do
        [[ -e $d ]] || continue
        [[ ${d##*/} =~ ^card[0-9]+$ ]] || continue
        drv=$(basename "$(readlink -f "$d/device/driver" 2>/dev/null)" 2>/dev/null) || drv=?
        out+=("$(basename "$d")=$drv")
    done
    if ((${#out[@]})); then
        printf '%s' "${out[*]}"
    else
        printf 'none'
    fi
}

MODPROBE_ARGS="runtime_engines=1 ga10x_gsp=1 gsp_abi=580 driver_version=580.178.04"
# virtual_display is a nvidia_rs_modeset parameter, not a nvidia_rs one.
MODESET_ARGS="virtual_display=0"

CONNECTOR=""
FRAMES=120
HOLD_MS=5000
PROBE_ONLY=0
RECOVER=0
REPORT_DIR=""
ROLLED_BACK=0
TOOK_OVER=0
STOCK_UNLOADED=0
BOUND_NODES=0
STOP_LACT=0
STOP_GREETER=0
LEAKED=0
DM_NAME=""
BOOT_ID=""
KERNEL=""
POLICY_STAMP="none"
LOG_DIR=""
RECOVERY_FILE=$WORK_DIR/recovery

usage() {
    cat <<EOF
Usage: $PROG [options]

Takes the GPU over, proves KMS modeset and page flips through
tools/kms-scanout.c, then always restores the stock driver.

  --probe-only       load nvidia_rs, dump the raw NV0073 display mask, roll back
  --connector NAME   drive this connector (default: first connected with modes)
  --frames N         page flips to run, 1..10000 (default $FRAMES)
  --hold-ms N        keep the last frame on screen for N ms, 0..600000 (default $HOLD_MS)
  --report DIR       report directory (default $SCRATCH_DIR/run-<timestamp>)
  --recover          finish the hand-back of a run that was killed mid-flight
  -h, --help         this text

The compiled helpers run as root from $WORK_DIR, and every log the script writes
as root lands there too; the report directory receives copies at the end.

When started from a terminal inside a live session the script re-execs itself
under setsid/nohup, because taking the GPU over kills that session. Set
NVDRIVER_NO_DETACH=1 to keep it in the foreground.

Report: \$REPORT_DIR/report.txt, verdict.txt, stage1.log, connectors.txt,
        dmesg.txt, drm-state.txt
EOF
}

say()  { printf '%s\n' "$*"; }
hdr()  { printf '\n=== %s ===\n' "$*"; }
warn() { printf 'WARN: %s\n' "$*" >&2; }
die()  { printf 'FATAL: %s\n' "$1" >&2; exit "${2:-1}"; }

# Accept only a bounded unsigned decimal. The text is checked before anything
# does arithmetic on it: `(( ... ))` evaluates its operands, so a value like
# `a[$(id)]` would run a command under root, and a value the helper cannot hold
# would still pass the check and start a full GPU takeover.
check_uint() {
    local opt=$1 val=$2 min=$3 max=$4

    [[ $val =~ ^(0|[1-9][0-9]{0,6})$ ]] ||
        die "$opt needs a plain decimal integer, got '$val'" 5
    (( 10#$val >= min && 10#$val <= max )) ||
        die "$opt must be between $min and $max, got $val" 5
}

# Copy a root-written log into the user-visible report directory without ever
# writing through what lives there: the copy is made inside the root-only work
# directory and moved into place, and rename(2) replaces a symlink instead of
# following it.
publish() {
    local name=$1 src=$LOG_DIR/$1 dst=$REPORT_DIR/$1 staged=$WORK_DIR/publish/$1

    [[ -e $src ]] || return 0
    mkdir -p "$WORK_DIR/publish" || return 1
    cp -f -- "$src" "$staged" || return 1
    chmod 0644 "$staged" 2>/dev/null || true
    if [[ -n ${SUDO_USER:-} && $SUDO_USER != root ]]; then
        chown "$SUDO_USER" "$staged" 2>/dev/null || true
    fi
    mv -fT -- "$staged" "$dst" || return 1
}

publish_all() {
    local f failed=0

    [[ -n $REPORT_DIR && -d $REPORT_DIR && -d $LOG_DIR ]] || return 0
    for f in "$LOG_DIR"/*; do
        [[ -e $f ]] || continue
        publish "${f##*/}" || failed=$((failed + 1))
    done
    if (( failed )); then
        # stderr is already closed by the time this runs, so the reason has to
        # land in the work directory; the caller turns the count into an exit code.
        printf '%s report file(s) could not be published into %s
' \
            "$failed" "$REPORT_DIR" >"$WORK_DIR/last-publish-error" 2>/dev/null || true
        return 1
    fi
    return 0
}

# A killed run leaves nothing in memory to finish the hand-back with, so the
# steps actually taken are recorded on disk while they happen; `--recover` reads
# this file and runs the same rollback path.
write_recovery() {
    local tmp=$RECOVERY_FILE.tmp

    [[ -n $WORK_DIR ]] || return 0
    BOOT_ID=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null) || BOOT_ID=""
    KERNEL=$(uname -r)
    POLICY_STAMP=$(policy_stamp)
    {
        printf 'TOOK_OVER=%d\n' "$TOOK_OVER"
        printf 'STOCK_UNLOADED=%d\n' "$STOCK_UNLOADED"
        printf 'BOUND_NODES=%d\n' "$BOUND_NODES"
        printf 'STOP_LACT=%d\n' "$STOP_LACT"
        printf 'STOP_GREETER=%d\n' "$STOP_GREETER"
        printf 'DM_NAME=%q\n' "${DM_NAME:-}"
        printf 'BOOT_ID=%q\n' "$BOOT_ID"
        printf 'KERNEL=%q\n' "$KERNEL"
        printf 'POLICY_STAMP=%q\n' "$POLICY_STAMP"
    } >"$tmp" 2>/dev/null || return 1
    mv -fT "$tmp" "$RECOVERY_FILE" 2>/dev/null || return 1
}

# Identity of the installer policy the record saw: a record left by an earlier
# boot or an earlier install must not license removing a policy file that a
# later install wrote under the same name.
policy_stamp() {
    local f=/etc/modprobe.d/nvdriver.conf

    if [[ -e $f ]]; then
        stat -c '%i:%Y:%s' -- "$f" 2>/dev/null || printf 'none'
    else
        printf 'none'
    fi
}

# A checkpoint that fails leaves the steps after it unrecorded, so the run stops
# instead of touching the machine with no way back: the exit trap then rolls the
# in-memory state back.
checkpoint() {
    write_recovery && return 0
    die "cannot update $RECOVERY_FILE; stopping before the next step" 1
}

dm_service() {
    local s
    for s in display-manager xdm sddm gdm lightdm lxdm greetd; do
        if [[ -x /etc/init.d/$s ]]; then
            printf '%s\n' "$s"
            return 0
        fi
    done
    return 1
}

# Every PID with an open fd on a DRM or NVIDIA node. fuser alone is not enough:
# a process can keep the fd in a child that fuser does not report, and a missed
# holder leaves nvidia_drm pinned. The /proc scan catches those.
holders() {
    local p
    {
        fuser /dev/dri/* /dev/nvidia* /dev/nvidia-rs* 2>/dev/null |
            tr -s ' ' '\n' | grep -E '^[0-9]+$'
        for p in /proc/[0-9]*; do
            [[ -d $p/fd ]] || continue
            if ls -l "$p/fd" 2>/dev/null | grep -qE '/(dev/dri/|dev/nvidia)'; then
                printf '%s\n' "${p#/proc/}"
            fi
        done
    } | sort -un
}

holders_desc() {
    local p out=()
    for p in $(holders); do
        out+=("$p($(cat "/proc/$p/comm" 2>/dev/null || echo '?'))")
    done
    if ((${#out[@]})); then
        printf '%s' "${out[*]}"
    else
        printf 'none'
    fi
}

# Kill every process that holds the GPU or a DRM node. The stock driver cannot
# be unloaded while kwin/Xwayland keep /dev/dri open.
kill_holders() {
    local sig=$1 p
    local -a pids=()
    while IFS= read -r p; do
        [[ -n $p ]] && pids+=("$p")
    done < <(holders)
    ((${#pids[@]})) || return 0
    say "  ${sig}: ${pids[*]}"
    kill "-$sig" "${pids[@]}" 2>/dev/null || true
}

bind_nodes() {
    if [[ -x $TOOLS_DIR/bind_dev_nodes.sh ]]; then
        "$TOOLS_DIR/bind_dev_nodes.sh" --bind ||
            { warn "could not bind the /dev/nvidia* aliases"; return 1; }
    else
        warn "bind_dev_nodes.sh not found, /dev/nvidia* aliases are not created"
        return 1
    fi
}

unbind_nodes() {
    [[ -x $TOOLS_DIR/bind_dev_nodes.sh ]] || return 0
    "$TOOLS_DIR/bind_dev_nodes.sh" --unbind
}

takeover() {
    hdr "takeover"
    TOOK_OVER=1
    # Record what this run is about to undo before anything is undone: if the
    # process is killed, only the file on disk can still finish the hand-back.
    # Without that record the run must not start, or a kill would strand the box.
    write_recovery ||
        die "cannot store the recovery record in $WORK_DIR; refusing to take the GPU over" 1

    # LACT talks to the GPU through the stock driver (NVML/NVAPI, DRM nodes).
    # Stop it unconditionally: a stale `status` must not leave it alive to
    # respawn mid-run (supervise-daemon --respawn-max 0 restarts it forever).
    if [[ -x /etc/init.d/lactd ]]; then
        # Before the stop, not after: a kill between the two would leave the
        # record saying nothing was stopped, and --recover would not restart it.
        STOP_LACT=1
        checkpoint
        rc-service lactd stop >/dev/null 2>&1 || true
    fi
    if pgrep -f 'lact daemon' >/dev/null 2>&1; then
        pkill -TERM -f 'lact daemon' >/dev/null 2>&1 || true
        sleep 1
        pgrep -f 'lact daemon' >/dev/null 2>&1 && pkill -KILL -f 'lact daemon' >/dev/null 2>&1 || true
        STOP_LACT=1
    fi
    if pgrep -f 'supervise-daemon lactd' >/dev/null 2>&1; then
        pkill -TERM -f 'supervise-daemon lactd' >/dev/null 2>&1 || true
    fi
    (( STOP_LACT )) && checkpoint

    local dm
    if dm=$(dm_service); then
        DM_NAME=$dm
        STOP_GREETER=1
        checkpoint
        rc-service "$dm" stop >/dev/null 2>&1 || warn "could not stop $dm"
    fi

    # The display manager can respawn kwin_wayland/Xwayland while the stock
    # modules are still being unloaded. Kill, wait for the fds to actually
    # close, and sweep again until nothing holds a node.
    local round
    for round in 1 2 3 4; do
        [[ -z $(holders) ]] && break
        kill_holders TERM
        sleep 2
        kill_holders KILL
        sleep 2
        pkill -TERM -x sddm >/dev/null 2>&1 || true
        [[ -n $(holders) ]] && say "  round $round holders: $(holders_desc)"
    done
    say "  holders after cleanup: $(holders_desc)"

    # fbcon keeps a reference on nvidia_drm through fb0; release the VT
    # console first so the first rmmod pass succeeds.
    if [[ -w /sys/class/vtconsole/vtcon1/bind ]]; then
        sh -c 'echo 0 > /sys/class/vtconsole/vtcon1/bind' || warn "could not unbind vtcon1"
    fi

    local m try remaining

    # Start from a clean nvdriver slate: a stack loaded earlier already owns a
    # DRM minor and, worse, skipped the procfs tree. Unload it so the whole
    # stack registers after the stock modules are gone.
    for m in nvidia_rs_drm nvidia_rs_modeset_bridge nvidia_rs_uvm_bridge \
             nvidia_rs_modeset nvidia_rs_peermem nvidia_rs; do
        lsmod | grep -q "^${m} " || continue
        say "  unloading stale $m"
        rmmod "$m" >/dev/null 2>&1 || true
    done
    # A stale modeset module would keep the old session's state and, worse, the
    # next modprobe would silently reuse it instead of the parameters below.
    if lsmod | grep -qE '^nvidia_rs(_modeset|_drm)? '; then
        die "a stale nvdriver module survived the unload: $(lsmod | grep '^nvidia_rs' | tr -s ' ' | tr '\n' ';')" 2
    fi

    for try in 1 2 3 4 5; do
        remaining=0
        for m in nvidia_drm nvidia_modeset nvidia_uvm nvidia; do
            if lsmod | grep -q "^${m} "; then
                rmmod "$m" >/dev/null 2>&1 || remaining=1
            fi
        done
        (( remaining == 0 )) && break
        say "  rmmod retry $try: $(for m in nvidia_drm nvidia_modeset nvidia_uvm nvidia; do
            [[ -d /sys/module/$m ]] && printf '%s=%s ' "$m" "$(cat "/sys/module/$m/refcnt" 2>/dev/null)"
        done)"
        sleep 1
    done
    if lsmod | grep -qE '^nvidia(_drm|_modeset|_uvm)? '; then
        lsmod | grep '^nvidia' || true
        say "  holders at failure: $(holders_desc)"
        die "stock nvidia is still loaded; cannot proceed" 2
    fi
    # From here on the machine has no stock driver, so the rollback path is
    # allowed to drop the installer policy and unbind the aliases: before this
    # point a refused takeover must not touch an installation it never replaced.
    STOCK_UNLOADED=1
    checkpoint

    say "  modprobe nvidia_rs $MODPROBE_ARGS"
    # shellcheck disable=SC2086
    modprobe nvidia_rs $MODPROBE_ARGS || die "modprobe nvidia_rs failed" 3
    # nvidia_rs_modeset must be loaded (with its parameters) before nvidia_rs_drm:
    # the dependency would otherwise pull it in with the built-in defaults.
    say "  modprobe nvidia_rs_modeset $MODESET_ARGS"
    # shellcheck disable=SC2086
    modprobe nvidia_rs_modeset $MODESET_ARGS || die "modprobe nvidia_rs_modeset failed" 3
    modprobe nvidia_rs_drm || die "modprobe nvidia_rs_drm failed" 3
    modprobe nvidia_rs_uvm_bridge >/dev/null 2>&1 || warn "nvidia_rs_uvm_bridge did not load"
    modprobe nvidia_rs_modeset_bridge >/dev/null 2>&1 || warn "nvidia_rs_modeset_bridge did not load"
    # The tool binds the aliases one at a time and can fail after the first, so
    # the responsibility is recorded before it runs: a partial bind must still
    # be undone by the rollback and by --recover.
    BOUND_NODES=1
    checkpoint
    bind_nodes || warn "could not bind every /dev/nvidia* alias; the rollback will unbind them"

    for try in 1 2 3 4 5 6 7 8 9 10; do
        CARD=$(find_card) && break
        sleep 1
    done
    # Never substitute a card that the symlink check did not accept: with a
    # second DRM device present, an arbitrary /dev/dri/cardN would be tested
    # instead of ours and the run would prove nothing.
    [[ -n $CARD ]] || die "no nvidia_rs DRM card after loading nvidia_rs_drm (cards: $(cards_desc))" 4
    say "  $CARD ready, virtual_display=$(cat /sys/module/nvidia_rs_modeset/parameters/virtual_display 2>/dev/null || echo '?')"
}

rollback() {
    (( ROLLED_BACK )) && return 0
    ROLLED_BACK=1
    hdr "rollback to stock driver"
    local rc=0

    # Nothing of the test runs any more, but a client left behind by it would
    # keep a node open and pin the modules.
    local p
    for p in $(holders); do
        kill -TERM "$p" 2>/dev/null || true
    done
    sleep 1
    for p in $(holders); do
        kill -KILL "$p" 2>/dev/null || true
    done

    # Drop the nvdriver policy files before anything touches /dev/nvidia*.
    # nvdriver.conf carries "alias char-major-195-* nvidia_rs" together with
    # blacklists for the stock modules, so the first char-195 lookup (udev,
    # nvidia-smi, a stale client) re-probes nvidia_rs right in the middle of the
    # rollback. nvidia_rs then owns /proc/driver/nvidia and the stock module dies
    # in nv_procfs_init() with "proc_dir_entry 'driver/nvidia' already
    # registered". The modules-load.d entry is what used to reload nvdriver on
    # the next boot and keep the blacklist in /etc after a reboot.
    #
    # This is installer policy, not something this script created: a run that
    # refused to take the GPU over (stock still pinned, stale nvdriver module)
    # must leave it exactly as it found it, or a refused test would still change
    # the next boot.
    local f now_stamp
    now_stamp=$(policy_stamp)
    if (( STOCK_UNLOADED )) && [[ $now_stamp != none && $now_stamp != "${POLICY_STAMP:-none}" ]]; then
        # Another install wrote the policy after this run recorded it: removing
        # it now would change the next boot of a driver this run never touched.
        say "  - installer policy changed since this run started; leaving it alone"
    elif (( STOCK_UNLOADED )); then
        for f in /etc/modprobe.d/nvdriver.conf \
                 /etc/modules-load.d/nvdriver.conf \
                 /etc/udev/rules.d/70-nvdriver.rules; do
            [[ -e $f ]] || continue
            say "  - remove $f"
            rm -f "$f" 2>/dev/null || warn "could not remove $f"
        done
        if command -v udevadm >/dev/null 2>&1; then
            udevadm control --reload-rules >/dev/null 2>&1 || true
        fi
    else
        say "  - installer policy left alone: this run never replaced the stock driver"
    fi

    if (( BOUND_NODES )); then
        unbind_nodes || { warn "could not unbind the /dev/nvidia* aliases"; rc=1; }
    fi

    local d
    if [[ -d /sys/bus/pci/drivers/nvidia_rs ]]; then
        for d in /sys/bus/pci/drivers/nvidia_rs/0000:*; do
            [[ -e $d ]] || continue
            echo "$(basename "$d")" > /sys/bus/pci/drivers/nvidia_rs/unbind 2>/dev/null || true
        done
    fi

    local m try
    # Reverse dependency order: drm depends on modeset, so drm goes first.
    for m in nvidia_rs_uvm_bridge nvidia_rs_modeset_bridge nvidia_rs_drm \
             nvidia_rs_modeset nvidia_rs_peermem nvidia_rs; do
        for try in 1 2 3; do
            lsmod | grep -q "^${m} " || break
            rmmod "$m" >/dev/null 2>&1 || sleep 1
        done
        if lsmod | grep -q "^${m} "; then
            warn "could not unload $m (refcnt $(cat "/sys/module/$m/refcnt" 2>/dev/null || echo '?'))"
            rc=1
        fi
    done

    # Nothing must reload nvdriver between the unload above and the stock modprobe
    # below: nvidia_rs claims /proc/driver/nvidia, and the stock 'nvidia' module
    # then fails in nv_procfs_init() with "proc_dir_entry 'driver/nvidia' already
    # registered" -> "NVRM: failed to initialize procfs." and never loads.
    for try in 1 2 3; do
        local reloaded=""
        for m in nvidia_rs nvidia_rs_modeset nvidia_rs_drm; do
            lsmod | grep -q "^${m} " && reloaded="$reloaded $m"
        done
        [[ -z $reloaded ]] && break
        warn "nvdriver reloaded during rollback:$reloaded (attempt $try) - unloading again"
        for m in nvidia_rs_uvm_bridge nvidia_rs_modeset_bridge nvidia_rs_drm \
                 nvidia_rs_modeset nvidia_rs_peermem nvidia_rs; do
            lsmod | grep -q "^${m} " || continue
            rmmod "$m" >/dev/null 2>&1 || true
        done
        sleep 1
    done

    local nvdriver_loaded=0
    for m in nvidia_rs nvidia_rs_modeset nvidia_rs_drm; do
        lsmod | grep -q "^${m} " && nvdriver_loaded=1
    done

    if (( nvdriver_loaded )); then
        warn "an nvdriver module is still loaded; stock nvidia cannot claim /proc/driver/nvidia"
        rc=1
    fi

    for m in nvidia nvidia_modeset nvidia_drm nvidia_uvm; do
        for try in 1 2 3; do
            lsmod | grep -q "^${m} " && break
            # -i ignores an `install` line in the installer policy: these modules
            # are being restored by the run that unloaded them, and that policy
            # belongs to an installation this run never replaced.
            modprobe -i "$m" >/dev/null 2>&1 || sleep 2
        done
        lsmod | grep -q "^${m} " || { warn "could not load stock $m"; rc=1; }
    done

    if (( rc )); then
        # Distinguish the two known blockers instead of always blaming BAR0.
        if (( ! nvdriver_loaded )) && [[ -e /proc/driver/nvidia ]]; then
            LEAKED=1
            warn "stale /proc/driver/nvidia left behind; stock nv_procfs_init() will fail until reboot"
        fi
        if grep -qi 'nvidia' /proc/iomem 2>/dev/null; then
            LEAKED=1
            warn "BAR region still reserved: $(grep -i 'nvidia' /proc/iomem | head -2 | tr -s ' ')"
            warn "stock nvidia cannot initialise until reboot"
        fi
    fi

    # The modules being present is not proof that the stock driver can drive the
    # GPU: a leaked procfs entry or a reserved BAR region still fails the first
    # open. Ask the driver itself, with a timeout of its own so a wedged open
    # cannot hang the rollback.
    if (( ! LEAKED )); then
        local ver
        if ver=$(timeout 20 nvidia-smi --query-gpu=driver_version --format=csv,noheader 2>/dev/null) &&
           [[ -n $ver ]]; then
            say "  stock driver: $(printf '%s' "$ver" | head -1)"
        else
            warn "stock modules loaded but nvidia-smi cannot query the GPU"
            rc=1
        fi
    else
        rc=1
    fi

    if (( STOP_LACT )) && [[ -x /etc/init.d/lactd ]]; then
        rc-service lactd start >/dev/null 2>&1 || { warn "could not start lactd"; rc=1; }
    fi
    local dm=${DM_NAME:-}
    if (( STOP_GREETER )); then
        [[ -n $dm ]] || dm=$(dm_service) || true
        if [[ -n $dm ]]; then
            rc-service "$dm" start >/dev/null 2>&1 || { warn "could not start $dm"; rc=1; }
        fi
    fi

    hdr "state after rollback"
    lsmod | grep -E '^nvidia' || { warn "no nvidia modules loaded"; rc=1; }
    if (( rc )); then
        warn "hand-back incomplete; $RECOVERY_FILE keeps the record for --recover"
    else
        rm -f "$RECOVERY_FILE" 2>/dev/null || true
    fi
    return "$rc"
}

cleanup() {
    local rc=$? rb=0
    if (( TOOK_OVER )); then
        rollback || rb=1
        (( rb )) && rc=1
        if [[ -n $LOG_DIR && -d $LOG_DIR ]]; then
            if (( LEAKED )); then
                printf 'rollback=leaked-region\n' >>"$LOG_DIR/verdict.txt"
            elif (( rb )); then
                printf 'rollback=failed\n' >>"$LOG_DIR/verdict.txt"
            else
                printf 'rollback=clean\n' >>"$LOG_DIR/verdict.txt"
            fi
        fi
    fi
    # Nothing is printed after this point: closing the pipe lets tee flush what
    # it still holds, so the report copy is the whole transcript rather than the
    # part written when the copy was taken.
    exec 1>&- 2>&-
    if [[ -n ${TEE_PID:-} ]]; then
        wait "$TEE_PID" 2>/dev/null || true
    else
        sleep 0.2
    fi
    # The copies are the evidence, so a failed publication is a failed run even
    # when the test itself passed.
    publish_all || rc=1
    exit "$rc"
}

# Finish the hand-back of a run that was killed. The record on disk says which
# steps were already taken, so this runs exactly the rollback the killed run
# could not: it never assumes a step happened and never repeats one it can undo
# twice (the policy files are removed by name, the aliases by tool).
recover_run() {
    [[ -r $RECOVERY_FILE ]] ||
        die "no recovery record at $RECOVERY_FILE; nothing to finish" 1
    # shellcheck disable=SC1090
    . "$RECOVERY_FILE"
    current_boot=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null) || current_boot=""
    if [[ -n ${BOOT_ID:-} && -n $current_boot && $BOOT_ID != "$current_boot" ]]; then
        say "  record is from an earlier boot: the driver state it describes is gone,"
        say "  only the installer policy and the /dev aliases can still be left behind"
    fi
    ROLLED_BACK=0

    hdr "recover a run that did not finish"
    say "record:      $RECOVERY_FILE"
    say "taken over:  $TOOK_OVER"
    say "stock gone:  $STOCK_UNLOADED"
    say "aliases:     $BOUND_NODES"
    say "lactd/dm:    $STOP_LACT/$STOP_GREETER ${DM_NAME:-}"

    if (( ! TOOK_OVER )); then
        say "the recorded run never started the takeover; nothing to undo"
        rm -f "$RECOVERY_FILE"
        exit 0
    fi
    if rollback; then
        say "hand-back complete"
        rm -f "$RECOVERY_FILE" 2>/dev/null || true
        hdr "recover: done"
        exit 0
    fi
    warn "hand-back still incomplete; the record is kept for another attempt"
    hdr "recover: failed"
    exit 1
}

# ------------------------------------------------------------------ options ---
while (($#)); do
    case $1 in
        --probe-only)   PROBE_ONLY=1; shift ;;
        --connector)    CONNECTOR=${2:?--connector needs a name}; shift 2 ;;
        --frames)       FRAMES=${2:?--frames needs a number}; shift 2 ;;
        --hold-ms)      HOLD_MS=${2:?--hold-ms needs a number}; shift 2 ;;
        --report)       REPORT_DIR=${2:?--report needs a directory}; shift 2 ;;
        --recover)      RECOVER=1; shift ;;
        -h|--help)      usage; exit 0 ;;
        *)              usage >&2; exit 5 ;;
    esac
done

(( EUID == 0 )) || die "run as root: sudo $PROG $*" 1

# Bounded values are validated as text before any arithmetic touches them.
check_uint --frames "$FRAMES" 1 10000
FRAMES=$((10#$FRAMES))
check_uint --hold-ms "$HOLD_MS" 0 600000
HOLD_MS=$((10#$HOLD_MS))
[[ -z $CONNECTOR || $CONNECTOR =~ ^[A-Za-z0-9_-]{1,32}$ ]] ||
    die "--connector must be a connector name such as HDMI-A-1" 5

WORK_DIR=$(realpath -m -- "$WORK_DIR") || die "cannot resolve $WORK_DIR" 1
RECOVERY_FILE=$WORK_DIR/recovery
install -d -m 0700 -o root -g root "$WORK_DIR" ||
    die "cannot create $WORK_DIR" 1
# One log directory per run: a shared one let a later run publish the previous
# run's stage1.log and verdict.txt, so a run that failed before stage 1 could
# report an earlier pass.
RUN_ID=$(date +%Y%m%d-%H%M%S)
LOG_DIR=$WORK_DIR/runs/$RUN_ID
install -d -m 0700 -o root -g root "$LOG_DIR" ||
    die "cannot create $LOG_DIR" 1

(( RECOVER )) && recover_run

# --- auto-detach -------------------------------------------------------------
# Taking over the GPU kills every holder of the DRM nodes, kwin_wayland
# included. If this script was started from a terminal inside that session, it
# dies with it (SIGHUP) before the EXIT trap can roll back. Re-exec under
# setsid/nohup when attached to a TTY or inside a Wayland/X session, unless we
# are already detached.
if [[ ${NVDRIVER_DETACHED:-0} != 1 && ${NVDRIVER_NO_DETACH:-0} != 1 ]] &&
   [[ -t 0 || -t 1 || -n ${WAYLAND_DISPLAY:-} || -n ${DISPLAY:-} ]]; then
    SELF=$(readlink -f "$0")
    if command -v setsid >/dev/null 2>&1; then
        DETACH_LOG=$WORK_DIR/detach-$(date +%Y%m%d-%H%M%S).log
        printf 'Detaching from this session: GPU takeover would kill it.\n'
        printf 'Console log: %s\n' "$DETACH_LOG"
        printf 'Report:      newest run-*/report.txt under %s\n' "$SCRATCH_DIR"
        # The tracked file is not executable, and it is run through bash so a
        # checkout without the mode bits still starts.
        NVDRIVER_DETACHED=1 nohup setsid bash "$SELF" "${ORIG_ARGS[@]}" \
            </dev/null >>"$DETACH_LOG" 2>&1 &
        printf 'Started detached (pid %s).\n' "$!"
        exit 0
    fi
    warn "setsid is unavailable; refusing to take over the GPU from a live session"
    die "re-run detached, e.g.: sudo setsid nohup bash $SELF ${ORIG_ARGS[*]} </dev/null &" 1
fi

if [[ -z $REPORT_DIR ]]; then
    REPORT_DIR="$SCRATCH_DIR/run-$RUN_ID"
fi
REPORT_DIR=$(realpath -m -- "$REPORT_DIR") || die "cannot resolve $REPORT_DIR" 1
# The work directory holds what root executes and every root-written log; giving
# it to the invoking user through --report would hand the test to that account.
case $REPORT_DIR/ in
    "$WORK_DIR"/*)  die "--report must not be inside $WORK_DIR" 5 ;;
esac
case $WORK_DIR/ in
    "$REPORT_DIR"/*) die "--report must not contain $WORK_DIR" 5 ;;
esac
[[ $REPORT_DIR != / ]] || die "--report must not be /" 5

# The directory stays root-owned: its path is chosen by the invoking user, so
# handing the directory itself to that account would let a later run put entries
# where root copies evidence. Only the published files change owner, below.
if [[ -e $REPORT_DIR || -L $REPORT_DIR ]]; then
    [[ -d $REPORT_DIR && ! -L $REPORT_DIR ]] ||
        die "$REPORT_DIR exists but is not a plain directory" 5
    [[ $(stat -c %u -- "$REPORT_DIR") == 0 ]] ||
        die "$REPORT_DIR is not owned by root; the test account must not own the report directory, use a new path" 5
else
    install -d -m 0755 -o root -g root -- "$REPORT_DIR" ||
        die "cannot create $REPORT_DIR" 1
fi
chmod 0755 "$REPORT_DIR" || die "cannot chmod $REPORT_DIR" 1

# Root writes into $LOG_DIR only; the copies reach $REPORT_DIR through publish()
# at the end of the run.
exec > >(tee -a "$LOG_DIR/report.txt") 2>&1
# The consumer of the transcript is a child of this shell; waiting for it is what
# makes the published report the whole run and not the part read so far.
TEE_PID=$!

trap cleanup EXIT
trap 'exit 143' INT TERM

hdr "scanout-retest"
say "kernel:    $(uname -r)"
say "report:    $REPORT_DIR"
say "work:      $WORK_DIR"
say "connector: ${CONNECTOR:-auto}"
say "stage:     $([[ $PROBE_ONLY == 1 ]] && echo probe || echo '1 (KMS modeset and page flips)')"

command -v gcc >/dev/null || die "gcc not found" 1
if (( PROBE_ONLY )); then
    [[ -e $TOOLS_DIR/nv_conn_probe.c ]] || die "missing $TOOLS_DIR/nv_conn_probe.c" 1
else
    [[ -e $TOOLS_DIR/kms-scanout.c ]] || die "missing $TOOLS_DIR/kms-scanout.c" 1
    pkg-config --exists libdrm || die "libdrm development files not found" 1
    # The only honest proof that scanout was programmed is the kernel log, so a
    # missing dmesg is a hard failure rather than a zero that looks like success.
    dmesg >/dev/null 2>&1 || die "cannot read the kernel log (dmesg); stage 1 needs it" 6
fi

takeover

# ------------------------------------------------------------------- probe ---
if (( PROBE_ONLY )); then
    hdr "probe: raw NV0073 display mask"
    PROBE_BIN=$WORK_DIR/nv_conn_probe
    # The probe only needs the UAPI drm headers; it does not link libdrm.
    gcc -O2 -Wall -Wextra -o "$PROBE_BIN" "$TOOLS_DIR/nv_conn_probe.c" \
        2>"$LOG_DIR/probe-build.log" ||
        die "nv_conn_probe build failed, see probe-build.log in the report" 5
    timeout 30 "$PROBE_BIN" --card "$CARD" 2>&1 | tee "$LOG_DIR/probe-mask.txt"
    prc=${PIPESTATUS[0]}
    if (( prc != 0 )); then
        printf 'probe=fail:%d\n' "$prc" >>"$LOG_DIR/verdict.txt"
        die "display-mask probe failed (exit $prc), see probe-mask.txt in the report" 1
    fi
    printf 'probe=pass\n' >>"$LOG_DIR/verdict.txt"
    hdr "probe-only: done"
    exit 0
fi

# ------------------------------------------------------------------ stage 1 ---
hdr "stage 1: KMS modeset and page flips"
HELPER=$WORK_DIR/kms-scanout
# shellcheck disable=SC2046
gcc -O2 -Wall -Wextra -o "$HELPER" "$TOOLS_DIR/kms-scanout.c" \
    $(pkg-config --cflags --libs libdrm) 2>"$LOG_DIR/build.log" ||
    die "kms-scanout build failed, see build.log in the report" 5

# The connector dump and the flips are bounded separately: a helper that hangs
# while enumerating must not consume the flip budget, and vice versa.
if ! timeout 30 "$HELPER" --card "$CARD" --list >"$LOG_DIR/connectors.txt" 2>&1; then
    die "connector enumeration failed or timed out, see connectors.txt in the report" 5
fi
say "  connectors: $(grep -c '^CONNECTOR' "$LOG_DIR/connectors.txt" 2>/dev/null || true), connected: $(grep -c '^CONNECTOR .* connected' "$LOG_DIR/connectors.txt" 2>/dev/null || true)"

# The hold is part of the budget: a helper asked to hold for ten minutes under
# a fixed one-minute timeout is killed and reported as a failed stage.
stage_timeout=$(( 30 + HOLD_MS / 1000 + FRAMES / 20 ))
(( stage_timeout < 60 )) && stage_timeout=60
stage1_cmd=(timeout "$stage_timeout" "$HELPER" --card "$CARD" --frames "$FRAMES" --hold-ms "$HOLD_MS")
[[ -n $CONNECTOR ]] && stage1_cmd+=(--connector "$CONNECTOR")

# The kernel log is the only honest evidence for the commits, so the window it
# is read through is pinned by content, not by a line count: a rotation between
# the two reads would otherwise make `tail -n +N` start in the middle of older
# records and report a clean run that was never checked.
DMESG_BEFORE=$LOG_DIR/dmesg-before.txt
dmesg >"$DMESG_BEFORE" 2>/dev/null ||
    die "cannot read the kernel log (dmesg) before the run" 6
dmesg_before=$(wc -l <"$DMESG_BEFORE")
dmesg_mark=$(tail -n 1 "$DMESG_BEFORE")

"${stage1_cmd[@]}" 2>&1 | tee "$LOG_DIR/stage1.log"
s1=${PIPESTATUS[0]}

if [[ -r /sys/kernel/debug/dri/0/state ]]; then
    cat /sys/kernel/debug/dri/0/state >"$LOG_DIR/drm-state.txt" 2>/dev/null || true
fi

DMESG_AFTER=$LOG_DIR/dmesg-after.txt
dmesg >"$DMESG_AFTER" 2>/dev/null ||
    die "cannot read the kernel log (dmesg) after the run; the flips cannot be attributed" 6
tail -n 150 "$DMESG_AFTER" >"$LOG_DIR/dmesg.txt" 2>/dev/null || true

if (( $(wc -l <"$DMESG_AFTER") < dmesg_before )) ||
   [[ $(sed -n "${dmesg_before}p" "$DMESG_AFTER") != "$dmesg_mark" ]]; then
    printf 'stage1=fail:log-rotated\n' >>"$LOG_DIR/verdict.txt"
    die "the kernel log rotated or lost records during the run; the flips cannot be attributed" 6
fi

# The helper reports flips as done even when the display engine rejects the
# commit (atomic_flush does not propagate commit_head errors), so the kernel log
# is the only honest evidence that scanout was programmed. A teardown that could
# not take the test pattern off the CRTC counts as a failed run too: it leaves a
# scanout behind that the next compositor would inherit.
commit_fail=$(tail -n +$((dmesg_before + 1)) "$DMESG_AFTER" |
    grep -cE 'flip commit failed|disable commit failed' || true)
say "  commit errors in dmesg (flip + disable): $commit_fail"

if (( s1 != 0 )); then
    printf 'stage1=fail:%d\n' "$s1" >>"$LOG_DIR/verdict.txt"
    die "stage 1 failed (exit $s1), see stage1.log in the report" 1
fi
if (( commit_fail > 0 )); then
    printf 'stage1=fail:commit-ebusy\n' >>"$LOG_DIR/verdict.txt"
    die "stage 1: display commits were rejected ($commit_fail), scanout not programmed" 1
fi
printf 'stage1=pass\n' >>"$LOG_DIR/verdict.txt"

hdr "done"
say "verdict:   $REPORT_DIR/verdict.txt"
exit 0
