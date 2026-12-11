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
#   work directory    root-only (/run/nvdriver-scanout): the compiled helpers
#                     and the detached-run console log live here, so no account
#                     but root can replace what root executes
#   report directory  readable by the invoking user (it holds the evidence);
#                     only text the script itself writes lands there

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
WORK_DIR=${NV_RS_SCANOUT_WORK:-/run/nvdriver-scanout}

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
REPORT_DIR=""
ROLLED_BACK=0
TOOK_OVER=0
STOP_LACT=0
STOP_GREETER=0
LEAKED=0

usage() {
    cat <<EOF
Usage: $PROG [options]

Takes the GPU over, proves KMS modeset and page flips through
tools/kms-scanout.c, then always restores the stock driver.

  --probe-only       load nvidia_rs, dump the raw NV0073 display mask, roll back
  --connector NAME   drive this connector (default: first connected with modes)
  --frames N         page flips to run (default $FRAMES)
  --hold-ms N        keep the last frame on screen for N ms (default $HOLD_MS)
  --report DIR       report directory (default $SCRATCH_DIR/run-<timestamp>)
  -h, --help         this text

The compiled helpers run as root from $WORK_DIR; the report directory holds
only the logs and the verdict.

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
            warn "could not bind the /dev/nvidia* aliases"
    else
        warn "bind_dev_nodes.sh not found, /dev/nvidia* aliases are not created"
    fi
}

unbind_nodes() {
    if [[ -x $TOOLS_DIR/bind_dev_nodes.sh ]]; then
        "$TOOLS_DIR/bind_dev_nodes.sh" --unbind ||
            warn "could not unbind the /dev/nvidia* aliases"
    fi
}

takeover() {
    hdr "takeover"
    TOOK_OVER=1

    # LACT talks to the GPU through the stock driver (NVML/NVAPI, DRM nodes).
    # Stop it unconditionally: a stale `status` must not leave it alive to
    # respawn mid-run (supervise-daemon --respawn-max 0 restarts it forever).
    if [[ -x /etc/init.d/lactd ]]; then
        rc-service lactd stop >/dev/null 2>&1 || true
        STOP_LACT=1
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

    local dm
    if dm=$(dm_service); then
        rc-service "$dm" stop >/dev/null 2>&1 || warn "could not stop $dm"
        STOP_GREETER=1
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
    bind_nodes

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
    local f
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

    if [[ -x $TOOLS_DIR/bind_dev_nodes.sh ]]; then
        "$TOOLS_DIR/bind_dev_nodes.sh" --unbind >/dev/null 2>&1 ||
            { warn "could not unbind the /dev/nvidia* aliases"; rc=1; }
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
            modprobe "$m" >/dev/null 2>&1 || sleep 2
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
    local dm
    if (( STOP_GREETER )) && dm=$(dm_service); then
        rc-service "$dm" start >/dev/null 2>&1 || { warn "could not start $dm"; rc=1; }
    fi

    hdr "state after rollback"
    lsmod | grep -E '^nvidia' || { warn "no nvidia modules loaded"; rc=1; }
    return "$rc"
}

cleanup() {
    local rc=$? rb=0
    if (( TOOK_OVER )); then
        rollback || rb=1
        (( rb )) && rc=1
        if [[ -n $REPORT_DIR && -d $REPORT_DIR ]]; then
            if (( LEAKED )); then
                printf 'rollback=leaked-region\n' >>"$REPORT_DIR/verdict.txt"
            elif (( rb )); then
                printf 'rollback=failed\n' >>"$REPORT_DIR/verdict.txt"
            else
                printf 'rollback=clean\n' >>"$REPORT_DIR/verdict.txt"
            fi
        fi
    fi
    exit "$rc"
}

# ------------------------------------------------------------------ options ---
while (($#)); do
    case $1 in
        --probe-only)   PROBE_ONLY=1; shift ;;
        --connector)    CONNECTOR=${2:?--connector needs a name}; shift 2 ;;
        --frames)       FRAMES=${2:?--frames needs a number}; shift 2 ;;
        --hold-ms)      HOLD_MS=${2:?--hold-ms needs a number}; shift 2 ;;
        --report)       REPORT_DIR=${2:?--report needs a directory}; shift 2 ;;
        -h|--help)      usage; exit 0 ;;
        *)              usage >&2; exit 5 ;;
    esac
done

(( EUID == 0 )) || die "run as root: sudo $PROG $*" 1
(( FRAMES > 0 )) || die "--frames must be greater than zero" 5
(( HOLD_MS >= 0 )) || die "--hold-ms cannot be negative" 5

install -d -m 0700 -o root -g root "$WORK_DIR" ||
    die "cannot create $WORK_DIR" 1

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
    REPORT_DIR="$SCRATCH_DIR/run-$(date +%Y%m%d-%H%M%S)"
fi
mkdir -p "$REPORT_DIR" || die "cannot create $REPORT_DIR" 1
# The report directory holds the evidence, so the invoking user must be able to
# read it after the run; it never holds anything root executes.
if [[ -n ${SUDO_USER:-} && $SUDO_USER != root ]]; then
    chown "$SUDO_USER" "$REPORT_DIR" || die "cannot chown $REPORT_DIR" 1
fi
chmod 0700 "$REPORT_DIR" || die "cannot chmod $REPORT_DIR" 1

exec > >(tee -a "$REPORT_DIR/report.txt") 2>&1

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
        2>"$REPORT_DIR/probe-build.log" ||
        die "nv_conn_probe build failed, see $REPORT_DIR/probe-build.log" 5
    timeout 30 "$PROBE_BIN" --card "$CARD" 2>&1 | tee "$REPORT_DIR/probe-mask.txt"
    prc=${PIPESTATUS[0]}
    if (( prc != 0 )); then
        printf 'probe=fail:%d\n' "$prc" >>"$REPORT_DIR/verdict.txt"
        die "display-mask probe failed (exit $prc), see $REPORT_DIR/probe-mask.txt" 1
    fi
    printf 'probe=pass\n' >>"$REPORT_DIR/verdict.txt"
    hdr "probe-only: done"
    exit 0
fi

# ------------------------------------------------------------------ stage 1 ---
hdr "stage 1: KMS modeset and page flips"
HELPER=$WORK_DIR/kms-scanout
# shellcheck disable=SC2046
gcc -O2 -Wall -Wextra -o "$HELPER" "$TOOLS_DIR/kms-scanout.c" \
    $(pkg-config --cflags --libs libdrm) 2>"$REPORT_DIR/build.log" ||
    die "kms-scanout build failed, see $REPORT_DIR/build.log" 5

# The connector dump and the flips are bounded separately: a helper that hangs
# while enumerating must not consume the flip budget, and vice versa.
if ! timeout 30 "$HELPER" --card "$CARD" --list >"$REPORT_DIR/connectors.txt" 2>&1; then
    die "connector enumeration failed or timed out, see $REPORT_DIR/connectors.txt" 5
fi
say "  connectors: $(grep -c '^CONNECTOR' "$REPORT_DIR/connectors.txt" 2>/dev/null || true), connected: $(grep -c '^CONNECTOR .* connected' "$REPORT_DIR/connectors.txt" 2>/dev/null || true)"

stage1_cmd=(timeout 60 "$HELPER" --card "$CARD" --frames "$FRAMES" --hold-ms "$HOLD_MS")
[[ -n $CONNECTOR ]] && stage1_cmd+=(--connector "$CONNECTOR")
dmesg_before=$(dmesg 2>/dev/null | wc -l)
"${stage1_cmd[@]}" 2>&1 | tee "$REPORT_DIR/stage1.log"
s1=${PIPESTATUS[0]}

if [[ -r /sys/kernel/debug/dri/0/state ]]; then
    cat /sys/kernel/debug/dri/0/state >"$REPORT_DIR/drm-state.txt" 2>/dev/null || true
fi
dmesg | tail -n 150 >"$REPORT_DIR/dmesg.txt" 2>/dev/null || true

# The helper reports flips as done even when the display engine rejects the
# commit (atomic_flush does not propagate commit_head errors), so the kernel log
# is the only honest evidence that scanout was programmed.
commit_fail=$(dmesg 2>/dev/null | tail -n +$((dmesg_before + 1)) |
    grep -c 'flip commit failed' || true)
say "  flip commit errors in dmesg: $commit_fail"

if (( s1 != 0 )); then
    printf 'stage1=fail:%d\n' "$s1" >>"$REPORT_DIR/verdict.txt"
    die "stage 1 failed (exit $s1), see $REPORT_DIR/stage1.log" 1
fi
if (( commit_fail > 0 )); then
    printf 'stage1=fail:commit-ebusy\n' >>"$REPORT_DIR/verdict.txt"
    die "stage 1: display commits were rejected ($commit_fail EBUSY), scanout not programmed" 1
fi
printf 'stage1=pass\n' >>"$REPORT_DIR/verdict.txt"

hdr "done"
say "verdict:   $REPORT_DIR/verdict.txt"
exit 0
