#!/usr/bin/env bash
# scanout-retest.sh - prove real scanout on the nvidia_rs clean-room driver.
#
# Three gates, each one a prerequisite for the next:
#   Stage 1  libdrm atomic modeset + page flips (tools/kms-scanout.c)
#   Stage 2  kwin_wayland --drm as user jam
#   Stage 3  full startplasma-wayland session + screenshot
#
# The script takes over the only GPU, so it runs as root and re-execs itself
# detached (setsid/nohup) whenever it starts from a live terminal or a Wayland/
# X session; taking the GPU over kills that session. It always restores the
# stock driver through a trap, whatever the outcome. Set NVDRIVER_NO_DETACH=1
# to keep it in the foreground (e.g. when already running under setsid).

set -uo pipefail

ORIG_ARGS=("$@")

PROG=${0##*/}
REPO_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# Reports must land in the invoking user's home, not /root: sudo sets HOME=/root,
# which silently buried run-20261208-232218 and the 23:47 run under /root.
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
TOOLS_DIR=$REPO_DIR/tools

# The kernel and its modules are built with clang, but `sudo` resets PATH
# (secure_path), so clang under /usr/lib/llvm/<ver>/bin is not found when this
# script runs via `sudo bash scanout-retest.sh`. Prepend the LLVM bin dir when clang
# is not already on PATH.
if ! command -v clang >/dev/null 2>&1; then
  for d in /usr/lib/llvm/*/bin; do
    if [ -x "$d/clang" ]; then
      PATH="$d:$PATH"
      export PATH
      break
    fi
  done
fi

CARD=${CARD:-}
# The nvdriver DRM card is not necessarily card0: if the stock stack was still
# loaded when nvidia_rs_drm registered (install.sh can hit that while the desktop
# runs), nvdriver lands on card1 and /dev/dri/card0 belongs to the stock driver.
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
USER_NAME=jam
USER_HOME=/home/jam
USER_RUNTIME=/run/user/1000
EGL_VENDOR=/usr/share/glvnd/egl_vendor.d/10_nvidia.json
MODPROBE_ARGS="runtime_engines=1 ga10x_gsp=1 gsp_abi=580 driver_version=580.178.04"
# virtual_display is a nvidia_rs_modeset parameter, not a nvidia_rs one.
MODESET_ARGS="virtual_display=0"

CONNECTOR=""
FRAMES=120
HOLD=30
DRY_RUN=0
STAGE1_ONLY=0
PROBE_ONLY=0
WITH_PLASMA=1
MODE=run
REPORT_DIR=""
ROLLED_BACK=0
TOOK_OVER=0
STOP_LACT=0
STOP_GREETER=0
ACL_DONE=0
RUNTIME_CREATED=0
PLASMA_PID=""
OVERALL=0
LEAKED=0

usage() {
    cat <<EOF
Usage: $PROG [options]

Takes over the GPU, proves KMS scanout, then KWin and Plasma, and always
restores the stock driver.

  --dry-run          print the plan, change nothing
  --stage1-only      stop after the KMS/page-flip gate
  --probe-only       load nvidia_rs, dump the raw NV0073 display mask, roll back
  --no-plasma        run Stage 1 and Stage 2 only
  --connector NAME   drive this connector (default: first connected with modes)
  --frames N         page flips for Stage 1 (default $FRAMES)
  --hold SEC         keep the Plasma desktop visible before rollback (default $HOLD)
  --report DIR       report directory (default $SCRATCH_DIR/run-<timestamp>)
  --rollback         only restore the stock driver
  -h, --help         this text

When started from a terminal inside a live session the script re-execs itself
under setsid/nohup, because taking the GPU over kills that session. Set
NVDRIVER_NO_DETACH=1 to keep it in the foreground.

Report: \$REPORT_DIR/report.txt, verdict.txt, stage1.log, kwin.log,
        plasma.log, screenshot.png
EOF
}

say()  { printf '%s\n' "$*"; }
hdr()  { printf '\n=== %s ===\n' "$*"; }
warn() { printf 'WARN: %s\n' "$*" >&2; }
die()  { printf 'FATAL: %s\n' "$1" >&2; exit "${2:-1}"; }

run() {
    if (( DRY_RUN )); then
        printf '  + %s\n' "$*"
        return 0
    fi
    "$@"
}

runq() {
    if (( DRY_RUN )); then
        printf '  + %s\n' "$*"
        return 0
    fi
    "$@" >/dev/null 2>&1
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
# be unloaded while plasmashell/kwin/Xwayland keep /dev/dri open.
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
        run "$TOOLS_DIR/bind_dev_nodes.sh" --bind
    else
        warn "bind_dev_nodes.sh not found, /dev/nvidia* aliases are not created"
    fi
}

unbind_nodes() {
    if [[ -x $TOOLS_DIR/bind_dev_nodes.sh ]]; then
        runq "$TOOLS_DIR/bind_dev_nodes.sh" --unbind || true
    fi
}

takeover() {
    hdr "takeover"
    if (( DRY_RUN )); then
        say "  + stop lactd, display-manager; kill GPU holders; unload stock nvidia"
        say "  + modprobe nvidia_rs $MODPROBE_ARGS"
        say "  + modprobe nvidia_rs_drm nvidia_rs_modeset $MODESET_ARGS nvidia_rs_uvm_bridge nvidia_rs_modeset_bridge"
        return 0
    fi
    TOOK_OVER=1

    # LACT talks to the GPU through the stock driver (NVML/NVAPI, DRM nodes).
    # Stop it unconditionally: a stale `status` must not leave it alive to
    # respawn mid-run (supervise-daemon --respawn-max 0 restarts it forever).
    if [[ -x /etc/init.d/lactd ]]; then
        runq rc-service lactd stop || true
        STOP_LACT=1
    fi
    if pgrep -f 'lact daemon' >/dev/null 2>&1; then
        runq pkill -TERM -f 'lact daemon' || true
        sleep 1
        pgrep -f 'lact daemon' >/dev/null 2>&1 && runq pkill -KILL -f 'lact daemon' || true
        STOP_LACT=1
    fi
    if pgrep -f 'supervise-daemon lactd' >/dev/null 2>&1; then
        runq pkill -TERM -f 'supervise-daemon lactd' || true
    fi

    local dm
    if dm=$(dm_service); then
        run rc-service "$dm" stop
        STOP_GREETER=1
    fi

    # The display manager can respawn kwin_wayland/Xwayland while the stock
    # modules are still being unloaded (seen 2026-12-03). Kill, wait for the
    # fds to actually close, and sweep again until nothing holds a node.
    local round
    for round in 1 2 3 4; do
        [[ -z $(holders) ]] && break
        kill_holders TERM
        sleep 2
        kill_holders KILL
        sleep 2
        runq pkill -TERM -x sddm || true
        [[ -n $(holders) ]] && say "  round $round holders: $(holders_desc)"
    done
    say "  holders after cleanup: $(holders_desc)"

    # fbcon keeps a reference on nvidia_drm through fb0; release the VT
    # console first so the first rmmod pass succeeds.
    if [[ -w /sys/class/vtconsole/vtcon1/bind ]]; then
        run sh -c 'echo 0 > /sys/class/vtconsole/vtcon1/bind' || true
    fi

    local m try remaining

    # Start from a clean nvdriver slate: a stack loaded earlier (install.sh used
    # to do that while the desktop held the stock modules) already owns a DRM
    # minor and, worse, skipped the procfs tree. Unload it so the whole stack
    # registers after the stock modules are gone.
    for m in nvidia_rs_drm nvidia_rs_modeset_bridge nvidia_rs_uvm_bridge \
             nvidia_rs_modeset nvidia_rs_peermem nvidia_rs; do
        lsmod | grep -q "^${m} " || continue
        say "  unloading stale $m"
        runq rmmod "$m" || true
    done

    for try in 1 2 3 4 5; do
        remaining=0
        for m in nvidia_drm nvidia_modeset nvidia_uvm nvidia; do
            if lsmod | grep -q "^${m} "; then
                runq rmmod "$m" || remaining=1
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
    run modprobe nvidia_rs $MODPROBE_ARGS || die "modprobe nvidia_rs failed" 3
    # nvidia_rs_modeset must be loaded (with its parameters) before nvidia_rs_drm:
    # the dependency would otherwise pull it in with the built-in defaults.
    say "  modprobe nvidia_rs_modeset $MODESET_ARGS"
    # shellcheck disable=SC2086
    runq modprobe nvidia_rs_modeset $MODESET_ARGS || warn "nvidia_rs_modeset did not load"
    runq modprobe nvidia_rs_drm || warn "nvidia_rs_drm did not load"
    runq modprobe nvidia_rs_uvm_bridge || warn "nvidia_rs_uvm_bridge did not load"
    runq modprobe nvidia_rs_modeset_bridge || warn "nvidia_rs_modeset_bridge did not load"
    bind_nodes

    for try in 1 2 3 4 5 6 7 8 9 10; do
        CARD=$(find_card) && break
        sleep 1
    done
    if [[ -z $CARD ]]; then
        # Fallback for nodes without a driver symlink: with stock unloaded, any
        # DRM card still present has to be the one nvdriver just registered.
        CARD=$(ls -1 /dev/dri/card[0-9]* 2>/dev/null | head -1)
    fi
    [[ -n $CARD ]] || die "no nvidia_rs DRM card after loading nvidia_rs_drm (have: $(ls -1 /dev/dri 2>/dev/null | tr '\n' ' '))" 4
    say "  $CARD ready, virtual_display=$(cat /sys/module/nvidia_rs_modeset/parameters/virtual_display 2>/dev/null || echo '?')"
}

rollback() {
    (( ROLLED_BACK )) && return 0
    ROLLED_BACK=1
    hdr "rollback to stock driver"

    # Stop anything the test started before touching modules.
    pkill -u "$USER_NAME" -x plasmashell 2>/dev/null || true
    pkill -u "$USER_NAME" -x kwin_wayland 2>/dev/null || true
    pkill -u "$USER_NAME" -f startplasma-wayland 2>/dev/null || true
    [[ -n $PLASMA_PID ]] && kill "$PLASMA_PID" 2>/dev/null || true
    rm -f "$USER_RUNTIME/wayland-nvdriver-test" 2>/dev/null || true
    if (( RUNTIME_CREATED )) && [[ -d $USER_RUNTIME ]]; then
        rmdir "$USER_RUNTIME" 2>/dev/null || true
        RUNTIME_CREATED=0
    fi

    if (( ACL_DONE )); then
        setfacl -x "u:$USER_NAME" /dev/input/event* 2>/dev/null || true
        ACL_DONE=0
    fi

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

    unbind_nodes

    if (( DRY_RUN )); then
        say "  + restore stock nvidia and display-manager"
        return 0
    fi

    local d
    if [[ -d /sys/bus/pci/drivers/nvidia_rs ]]; then
        for d in /sys/bus/pci/drivers/nvidia_rs/0000:*; do
            [[ -e $d ]] || continue
            echo "$(basename "$d")" > /sys/bus/pci/drivers/nvidia_rs/unbind 2>/dev/null || true
        done
    fi

    local m try rc=0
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
    local try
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

    if (( STOP_LACT )) && [[ -x /etc/init.d/lactd ]]; then
        rc-service lactd start >/dev/null 2>&1 || warn "could not start lactd"
    fi
    local dm
    if (( STOP_GREETER )) && dm=$(dm_service); then
        rc-service "$dm" start >/dev/null 2>&1 || warn "could not start $dm"
    fi

    hdr "state after rollback"
    lsmod | grep -E '^nvidia' || { warn "no nvidia modules loaded"; rc=1; }
    /usr/bin/nvidia-smi --query-gpu=driver_version --format=csv,noheader 2>/dev/null |
        sed 's/^/  stock driver: /' || true
    return "$rc"
}

cleanup() {
    local rc=$? rb=0
    if (( ! DRY_RUN )) && (( TOOK_OVER )) && [[ $MODE == run ]]; then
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
        --dry-run)      DRY_RUN=1; shift ;;
        --stage1-only)  STAGE1_ONLY=1; shift ;;
        --probe-only)   PROBE_ONLY=1; shift ;;
        --no-plasma)    WITH_PLASMA=0; shift ;;
        --connector)    CONNECTOR=${2:?--connector needs a name}; shift 2 ;;
        --frames)       FRAMES=${2:?--frames needs a number}; shift 2 ;;
        --hold)         HOLD=${2:?--hold needs seconds}; shift 2 ;;
        --report)       REPORT_DIR=${2:?--report needs a directory}; shift 2 ;;
        --rollback)     MODE=rollback; shift ;;
        -h|--help)      usage; exit 0 ;;
        *)              usage >&2; exit 5 ;;
    esac
done

(( EUID == 0 )) || die "run as root: sudo $PROG $*" 1

# --- auto-detach -------------------------------------------------------------
# Taking over the GPU kills every holder of the DRM nodes, kwin_wayland
# included. If this script was started from a terminal inside that session, it
# dies with it (SIGHUP) before the EXIT trap can roll back. Re-exec under
# setsid/nohup when attached to a TTY or inside a Wayland/X session, unless we
# are already detached, doing a dry run, or only restoring the stock driver.
if [[ ${NVDRIVER_DETACHED:-0} != 1 && ${NVDRIVER_NO_DETACH:-0} != 1 ]] &&
   (( ! DRY_RUN )) && [[ $MODE != rollback ]] &&
   [[ -t 0 || -t 1 || -n ${WAYLAND_DISPLAY:-} || -n ${DISPLAY:-} ]]; then
    SELF=$(readlink -f "$0")
    if command -v setsid >/dev/null 2>&1; then
        DETACH_LOG=$SCRATCH_DIR/detach-$(date +%Y%m%d-%H%M%S).log
        mkdir -p "$SCRATCH_DIR" 2>/dev/null || true
        printf 'Detaching from this session: GPU takeover would kill it.\n'
        printf 'Console log: %s\n' "$DETACH_LOG"
        printf 'Report:      newest run-*/report.txt under %s\n' "$SCRATCH_DIR"
        NVDRIVER_DETACHED=1 nohup setsid "$SELF" "${ORIG_ARGS[@]}" \
            </dev/null >>"$DETACH_LOG" 2>&1 &
        printf 'Started detached (pid %s).\n' "$!"
        exit 0
    fi
    warn "setsid is unavailable; refusing to take over the GPU from a live session"
    die "re-run detached, e.g.: sudo setsid nohup $SELF ${ORIG_ARGS[*]} </dev/null &" 1
fi

if [[ -z $REPORT_DIR ]]; then
    REPORT_DIR="$SCRATCH_DIR/run-$(date +%Y%m%d-%H%M%S)"
fi
mkdir -p "$REPORT_DIR" || die "cannot create $REPORT_DIR" 1
# The run directory holds root-executed helper binaries and root-owned logs, so
# it must never be writable by other accounts.  Stage 2/3 run as the invoking
# user and still need to drop the screenshot in, so hand the directory to that
# user instead of widening the mode: root keeps full access regardless, and no
# other local account can replace the binaries we execute from here.
if (( ! DRY_RUN )); then
    if [[ -n ${SUDO_USER:-} && $SUDO_USER != root ]]; then
        chown "$SUDO_USER" "$REPORT_DIR" || die "cannot chown $REPORT_DIR" 1
    fi
    chmod 0700 "$REPORT_DIR" || die "cannot chmod $REPORT_DIR" 1
fi

exec > >(tee -a "$REPORT_DIR/report.txt") 2>&1

if [[ $MODE == rollback ]]; then
    if (( ! DRY_RUN )); then
        rollback
        exit $?
    fi
    rollback
    exit 0
fi

trap cleanup EXIT
trap 'exit 143' INT TERM

hdr "scanout-retest"
say "kernel:    $(uname -r)"
say "report:    $REPORT_DIR"
say "connector: ${CONNECTOR:-auto}"
if (( PROBE_ONLY )); then
    stages="probe"
else
    stages="stage1"
    (( STAGE1_ONLY )) || stages="$stages, stage2"
    (( WITH_PLASMA && ! STAGE1_ONLY )) && stages="$stages, stage3"
fi
say "stages:    $stages"
say "hold:      ${HOLD}s"
(( DRY_RUN )) && say "dry-run:   no changes will be made"

if (( ! DRY_RUN )); then
    command -v gcc >/dev/null || die "gcc not found" 1
    pkg-config --exists libdrm || die "libdrm development files not found" 1
    if (( PROBE_ONLY )); then
        [[ -e $TOOLS_DIR/nv_conn_probe.c ]] || die "missing $TOOLS_DIR/nv_conn_probe.c" 1
    else
        [[ -e $TOOLS_DIR/kms-scanout.c ]] || die "missing $TOOLS_DIR/kms-scanout.c" 1
        [[ -d $USER_RUNTIME ]] || die "$USER_RUNTIME is missing" 1
    fi
fi

takeover

# ------------------------------------------------------------------- probe ---
if (( PROBE_ONLY )); then
    hdr "probe: raw NV0073 display mask"
    PROBE_BIN=$REPORT_DIR/nv_conn_probe
    if (( DRY_RUN )); then
        say "  + gcc -O2 -Wall -Wextra -o $PROBE_BIN $TOOLS_DIR/nv_conn_probe.c"
        say "  + $PROBE_BIN --card ${CARD:-/dev/dri/cardN} | tee $REPORT_DIR/probe-mask.txt"
        exit 0
    fi
    # The probe only needs the UAPI drm headers; it does not link libdrm.
    gcc -O2 -Wall -Wextra -o "$PROBE_BIN" "$TOOLS_DIR/nv_conn_probe.c" \
        2>"$REPORT_DIR/probe-build.log" ||
        die "nv_conn_probe build failed, see $REPORT_DIR/probe-build.log" 5
    "$PROBE_BIN" --card "$CARD" 2>&1 | tee "$REPORT_DIR/probe-mask.txt"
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
HELPER=$REPORT_DIR/kms-scanout
if (( DRY_RUN )); then
    say "  + gcc -O2 -Wall -Wextra -o $HELPER $TOOLS_DIR/kms-scanout.c \$(pkg-config --cflags --libs libdrm)"
    say "  + $HELPER --card $CARD --list > connectors.txt"
    if [[ -n $CONNECTOR ]]; then
        say "  + timeout 60 $HELPER --card $CARD --connector $CONNECTOR --frames $FRAMES --hold-ms 5000"
    else
        say "  + timeout 60 $HELPER --card $CARD --frames $FRAMES --hold-ms 5000"
    fi
else
    # shellcheck disable=SC2046
    gcc -O2 -Wall -Wextra -o "$HELPER" "$TOOLS_DIR/kms-scanout.c" \
        $(pkg-config --cflags --libs libdrm) 2>"$REPORT_DIR/build.log" ||
        die "kms-scanout build failed, see $REPORT_DIR/build.log" 5

    "$HELPER" --card "$CARD" --list >"$REPORT_DIR/connectors.txt" 2>&1 || true
    say "  connectors: $(grep -c '^CONNECTOR' "$REPORT_DIR/connectors.txt" 2>/dev/null || true), connected: $(grep -c '^CONNECTOR .* connected' "$REPORT_DIR/connectors.txt" 2>/dev/null || true)"

    stage1_cmd=(timeout 60 "$HELPER" --card "$CARD" --frames "$FRAMES" --hold-ms 5000)
    [[ -n $CONNECTOR ]] && stage1_cmd+=(--connector "$CONNECTOR")
    dmesg_before=$(dmesg 2>/dev/null | wc -l)
    "${stage1_cmd[@]}" 2>&1 | tee "$REPORT_DIR/stage1.log"
    s1=${PIPESTATUS[0]}

    if [[ -r /sys/kernel/debug/dri/0/state ]]; then
        cat /sys/kernel/debug/dri/0/state >"$REPORT_DIR/drm-state.txt" 2>/dev/null || true
    fi
    dmesg | tail -n 150 >"$REPORT_DIR/dmesg.txt" 2>/dev/null || true

    # The helper reports flips as done even when the display engine rejects the
    # commit (atomic_flush does not propagate commit_head errors), so the
    # kernel log is the only honest evidence that scanout was programmed.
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
    say "  RESULT: pass"
    printf 'stage1=pass\n' >>"$REPORT_DIR/verdict.txt"
fi

if (( STAGE1_ONLY )); then
    hdr "stage1-only: done"
    exit 0
fi

# ------------------------------------------------------------------ stage 2 ---
hdr "stage 2: kwin_wayland --drm"
if (( DRY_RUN )); then
    say "  + setfacl -m u:$USER_NAME:rw /dev/input/event*"
    say "  + runuser -u $USER_NAME -- dbus-run-session -- kwin_wayland --drm -s nvdriver-test (15s)"
else
    # logind removes /run/user/1000 when the session is killed; KWin needs it
    # for its socket, lock file and dbus.
    if [[ ! -d $USER_RUNTIME ]]; then
        if install -d -m 0700 -o "$USER_NAME" -g "$USER_NAME" "$USER_RUNTIME"; then
            RUNTIME_CREATED=1
        else
            warn "could not create $USER_RUNTIME"
        fi
    fi

    if compgen -G '/dev/input/event*' >/dev/null; then
        setfacl -m "u:$USER_NAME:rw" /dev/input/event* 2>/dev/null && ACL_DONE=1 ||
            warn "setfacl on /dev/input/event* failed; KWin may start without input"
    fi

    runuser -u "$USER_NAME" -- env \
        HOME="$USER_HOME" XDG_RUNTIME_DIR="$USER_RUNTIME" \
        LC_ALL=C.UTF-8 LANG=C.UTF-8 \
        XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=KDE \
        KWIN_DRM_DEVICES="$CARD" GBM_BACKEND=nvidia-drm \
        __EGL_VENDOR_LIBRARY_FILENAMES="$EGL_VENDOR" \
        LIBGL_ALWAYS_SOFTWARE=0 QT_QPA_PLATFORM=wayland \
        dbus-run-session -- kwin_wayland --drm -s nvdriver-test \
        >"$REPORT_DIR/kwin.log" 2>&1 &
    kwin_pid=$!
    sleep 15

    # Read-only proof that KWin actually committed a mode on our CRTCs.
    s2_crtc=1
    "$HELPER" --card "$CARD" --status >"$REPORT_DIR/kwin-crtc.txt" 2>&1 && s2_crtc=0

    if ! kill -0 "$kwin_pid" 2>/dev/null; then
        s2=1
        printf 'stage2=fail:exited\n' >>"$REPORT_DIR/verdict.txt"
        warn "kwin_wayland exited early, see $REPORT_DIR/kwin.log"
    elif (( s2_crtc != 0 )); then
        s2=1
        printf 'stage2=fail:no-active-crtc\n' >>"$REPORT_DIR/verdict.txt"
        warn "kwin_wayland is running but no CRTC is active, see $REPORT_DIR/kwin-crtc.txt"
    else
        s2=0
    fi

    if grep -qiE 'Failed to create GBM|EGL not initialized|Failed to open DRM|Atomic modesetting failed|failed to become drm master' \
            "$REPORT_DIR/kwin.log" 2>/dev/null; then
        s2=1
        grep -iE 'Failed to create GBM|EGL not initialized|Failed to open DRM|Atomic modesetting failed|failed to become drm master' \
            "$REPORT_DIR/kwin.log" | head -5 >>"$REPORT_DIR/verdict.txt" || true
    fi

    kill -TERM "$kwin_pid" 2>/dev/null || true
    sleep 2
    kill -KILL "$kwin_pid" 2>/dev/null || true
    wait "$kwin_pid" 2>/dev/null || true
    pkill -u "$USER_NAME" -x kwin_wayland 2>/dev/null || true
    rm -f "$USER_RUNTIME/wayland-nvdriver-test" 2>/dev/null || true

    if (( s2 != 0 )); then
        die "stage 2 failed, see $REPORT_DIR/kwin.log" 1
    fi
    say "  RESULT: pass"
    printf 'stage2=pass\n' >>"$REPORT_DIR/verdict.txt"
fi

# ------------------------------------------------------------------ stage 3 ---
if (( WITH_PLASMA )); then
    hdr "stage 3: Plasma session"
    if (( DRY_RUN )); then
        say "  + runuser -u $USER_NAME -- dbus-run-session -- startplasma-wayland"
        say "  + kscreen-doctor -o; spectacle -b -n -f -o screenshot.png"
        say "  + hold ${HOLD}s, then rollback"
        printf 'stage3=dry-run\n' >>"$REPORT_DIR/verdict.txt"
    else
        runuser -u "$USER_NAME" -- env \
            HOME="$USER_HOME" XDG_RUNTIME_DIR="$USER_RUNTIME" \
            LC_ALL=C.UTF-8 LANG=C.UTF-8 \
            XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=KDE \
            DESKTOP_SESSION=plasma QT_QPA_PLATFORM=wayland \
            KWIN_DRM_DEVICES="$CARD" GBM_BACKEND=nvidia-drm \
            __EGL_VENDOR_LIBRARY_FILENAMES="$EGL_VENDOR" \
            LIBGL_ALWAYS_SOFTWARE=0 \
            dbus-run-session -- startplasma-wayland \
            >"$REPORT_DIR/plasma.log" 2>&1 &
        PLASMA_PID=$!

        shell_pid=""
        for _ in $(seq 1 40); do
            shell_pid=$(pgrep -u "$USER_NAME" -x plasmashell | head -1)
            [[ -n $shell_pid ]] && break
            sleep 1
        done

        if [[ -z $shell_pid ]]; then
            printf 'stage3=fail:no-plasmashell\n' >>"$REPORT_DIR/verdict.txt"
            warn "plasmashell did not start, see $REPORT_DIR/plasma.log"
            s3=1
            OVERALL=1
        else
            say "  plasmashell pid $shell_pid"

            bus=$(tr '\0' '\n' <"/proc/$shell_pid/environ" 2>/dev/null |
                  sed -n 's/^DBUS_SESSION_BUS_ADDRESS=//p' | head -1)
            wl=$(tr '\0' '\n' <"/proc/$shell_pid/environ" 2>/dev/null |
                 sed -n 's/^WAYLAND_DISPLAY=//p' | head -1)
            say "  bus=${bus:-?} wayland=${wl:-?}"

            sess_env=(HOME="$USER_HOME" XDG_RUNTIME_DIR="$USER_RUNTIME"
                      LC_ALL=C.UTF-8 LANG=C.UTF-8
                      WAYLAND_DISPLAY="${wl:-wayland-0}" QT_QPA_PLATFORM=wayland)
            [[ -n $bus ]] && sess_env+=(DBUS_SESSION_BUS_ADDRESS="$bus")

            runuser -u "$USER_NAME" -- env "${sess_env[@]}" \
                kscreen-doctor -o >"$REPORT_DIR/outputs.txt" 2>&1 || true

            runuser -u "$USER_NAME" -- env "${sess_env[@]}" \
                timeout 30 spectacle -b -n -f -o "$REPORT_DIR/screenshot.png" \
                >>"$REPORT_DIR/plasma.log" 2>&1 || true

            s3_crtc=1
            "$HELPER" --card "$CARD" --status >"$REPORT_DIR/plasma-crtc.txt" 2>&1 && s3_crtc=0

            if [[ -s $REPORT_DIR/screenshot.png ]] && python3 - "$REPORT_DIR/screenshot.png" <<'PY'
import sys
from PIL import Image, ImageStat
p = sys.argv[1]
im = Image.open(p).convert("RGB")
st = ImageStat.Stat(im)
mean = sum(st.mean) / 3.0
colors = len(im.getcolors(maxcolors=1 << 20) or [])
print(f"size={im.size[0]}x{im.size[1]} mean={mean:.1f} colors={colors}")
raise SystemExit(0 if mean > 15 and colors > 100 else 1)
PY
            then
                say "  screenshot: not black"
                if (( s3_crtc == 0 )); then
                    printf 'stage3=pass\n' >>"$REPORT_DIR/verdict.txt"
                else
                    say "  no active CRTC while Plasma runs, see plasma-crtc.txt"
                    printf 'stage3=partial:no-active-crtc\n' >>"$REPORT_DIR/verdict.txt"
                fi
                s3=0
            else
                say "  screenshot: missing or black"
                printf 'stage3=partial:screenshot\n' >>"$REPORT_DIR/verdict.txt"
                s3=0
            fi

            say "  holding Plasma for ${HOLD}s"
            sleep "$HOLD"
        fi
    fi
else
    printf 'stage3=skipped\n' >>"$REPORT_DIR/verdict.txt"
fi

hdr "done"
say "verdict:   $REPORT_DIR/verdict.txt"
exit "$OVERALL"
