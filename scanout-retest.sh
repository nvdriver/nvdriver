#!/usr/bin/env bash
# scanout-retest.sh - read-only scanout gate for the nvidia_rs clean-room driver.
#
# One gate: a libdrm atomic modeset, page flips and a clean teardown through
# tools/kms-scanout.c on the DRM card that nvidia_rs owns, with the driver that
# is loaded right now.
#
# The driver must already be loaded when this runs. The gate never loads,
# unloads, rebinds or reconfigures anything, stops no service, kills no process
# and writes no host configuration. That is the whole point: without a takeover
# step there is nothing to roll back and no recovery record to keep, so a run
# that is killed leaves the machine exactly as it found it. Anything that
# changes host state belongs to the installation path (building and installing
# the modules, or install.sh), not here.
#
# The gate runs as the invoking user or as root; both work as long as the card
# node is accessible to the caller. Verdicts are written to verdict.txt as
# stage1=... and probe=... lines, and the kernel log window decides whether
# scanout was really programmed.
#
# The probe is fully read-only: it asks the driver for the display mask and
# changes nothing. The flip stage is not: it takes scanout over on the chosen
# card and drives frames, so the screen can go blank and stay blank after the
# run until whatever owned it repaints. Modules and services are still untouched
# in both.
#
# Two directories are used:
#   work directory    compiled helpers, the per-run logs and the publish staging
#                     area; the helpers are executed from it, so it has to live
#                     on a filesystem that allows execution - /run and /tmp are
#                     mounted noexec on this host
#   report directory  chosen by the caller and user-visible; it receives copies
#                     of the text logs at the end of the run, never anything
#                     executable, and nothing here changes its ownership or mode

set -uo pipefail

PROG=${0##*/}
REPO_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
TOOLS_DIR=$REPO_DIR/tools

CONNECTOR=""
FRAMES=120
HOLD_MS=5000
PROBE_ONLY=0
REPORT_DIR=""
LOG_DIR=""
# Per-run staging for the published copies; only ever set by init_work_dir().
STAGE_DIR=""
# Device and inode of the report directory that init_report_dir() approved:
# every publication re-checks them instead of trusting the path alone.
REPORT_ID=""
# Token written into the claim this run takes on the report directory, so a
# release removes its own claim only and never the one a later run took.
CLAIM_TOKEN=""
CARD=""
# Empty means "pick a default in init_work_dir": the helpers are executed from
# here, so the choice has to be exec-capable, and a root run must not depend on
# the invoking account.
WORK_DIR=${NV_RS_SCANOUT_WORK:-}

# Published copies of the text evidence: nothing executable and nothing that
# stays writable after the run.
# verdict.txt comes last: while the copies are being made, a missing verdict is
# a report that says nothing, whereas a verdict without logs reads as a pass.
ARTIFACTS=(report.txt stage1.log connectors.txt probe-mask.txt
           build.log probe-build.log
           dmesg.txt dmesg-before.txt dmesg-after.txt drm-state.txt
           verdict.txt)

usage() {
    cat <<EOF
Usage: $PROG [options]

Scanout gate for the already-loaded nvidia_rs driver: proves KMS modeset and
page flips through tools/kms-scanout.c on the DRM card that driver owns. No
module is loaded or unloaded, no service is started or stopped, no process is
killed and no configuration is written, so the result describes the driver that
is loaded right now.

  --probe-only       ask for the raw NV0073 display mask and change nothing
  (default)          drive a modeset and page flips: this DOES take scanout over,
                     so the screen can blank and stay blank until its owner
                     repaints; nothing outside the display is touched

  --probe-only       dump the raw NV0073 display mask instead of the flip stage
  --connector NAME   drive this connector (default: first connected with modes)
  --frames N         page flips to run, 1..10000 (default $FRAMES)
  --hold-ms N        keep the last frame on screen for N ms, 0..600000 (default $HOLD_MS)
  --report DIR       report directory (default \${SCANOUT_REPORT_ROOT:-\$HOME/nvdriver-scanout}/run-<timestamp>)
  -h, --help         this text

The nvidia_rs driver must be loaded and bound before the gate starts; it refuses
to run otherwise and never loads anything itself. Build and install the modules
(for example make modules_install plus loading the module, or install.sh) first.

The helpers are compiled into \$WORK_DIR and executed from there
(NV_RS_SCANOUT_WORK overrides the directory); the report directory receives
copies of the logs at the end.

Report: \$REPORT_DIR/report.txt, verdict.txt, stage1.log, connectors.txt,
        probe-mask.txt, build.log, probe-build.log, dmesg.txt, dmesg-before.txt,
        dmesg-after.txt, drm-state.txt
EOF
}

say()  { printf '%s\n' "$*"; }
hdr()  { printf '\n=== %s ===\n' "$*"; }
die()  { printf 'FATAL: %s\n' "$1" >&2; exit "${2:-1}"; }

# Accept only a bounded unsigned decimal. The text is checked before anything
# does arithmetic on it: `(( ... ))` evaluates its operands, so a value like
# `a[$(id)]` would run a command, and a value the helper cannot hold would still
# pass the check and start a full stage.
check_uint() {
    local opt=$1 val=$2 min=$3 max=$4

    [[ $val =~ ^(0|[1-9][0-9]{0,6})$ ]] ||
        die "$opt needs a plain decimal integer, got '$val'" 5
    (( 10#$val >= min && 10#$val <= max )) ||
        die "$opt must be between $min and $max, got $val" 5
}

# Name of the driver that owns a sysfs DRM card, or nothing when the card has no
# device/driver link. Both callers below ask that one question, so it is asked in
# one place.
card_driver() {
    local link=$1/device/driver drv

    [[ -e $link ]] || return 1
    drv=$(basename "$(readlink -f -- "$link" 2>/dev/null)" 2>/dev/null) || return 1
    [[ -n $drv ]] || return 1
    printf '%s' "$drv"
}

# The nvdriver DRM card is not necessarily card0: if the stock stack was still
# loaded when nvidia_rs_drm registered, nvdriver lands on card1 and
# /dev/dri/card0 belongs to the stock driver. Only a node whose driver symlink
# resolves to nvidia_rs is accepted; anything else is reported, never guessed.
find_card() {
    local d name

    for d in /sys/class/drm/card[0-9]*; do
        name=${d##*/}
        # card0-DP-1 and friends match the glob; only the card is a DRM node.
        [[ $name =~ ^card[0-9]+$ ]] || continue
        [[ -e /dev/dri/$name ]] || continue
        [[ $(card_driver "$d") == nvidia_rs ]] || continue
        printf '/dev/dri/%s\n' "$name"
        return 0
    done
    return 1
}

# Every DRM card and the driver that owns it, for the failure message only.
cards_desc() {
    local d out=()

    for d in /sys/class/drm/card[0-9]*; do
        [[ ${d##*/} =~ ^card[0-9]+$ ]] || continue
        out+=("${d##*/}=$(card_driver "$d" || printf '?')")
    done
    if ((${#out[@]})); then
        printf '%s' "${out[*]}"
    else
        printf 'none'
    fi
}

# A directory is usable only if a script stored there can be executed: a tmpfs
# mounted noexec turns the helper into "Permission denied" mid-run, which is what
# /run did on this host. The probe is a throwaway shell script, so nothing is
# inferred from the mount options or from the filesystem type.
can_exec_in() {
    local probe=$1/.exec-probe-$$

    printf '#!/bin/sh\nexit 0\n' >"$probe" 2>/dev/null || return 1
    chmod 0700 "$probe" 2>/dev/null || { rm -f -- "$probe"; return 1; }
    if "$probe" >/dev/null 2>&1; then
        rm -f -- "$probe"
        return 0
    fi
    rm -f -- "$probe"
    return 1
}

# The helpers are compiled here and then executed, so no component of the path
# may be writable by an account that is not the one running the gate: a
# world-writable leaf, or a world-writable ancestor such as /tmp, lets another
# account swap the binary between the build and the exec. The leaf additionally
# has to belong to the expected account, while ancestors may belong to root as
# long as they are not writable by group or other (/home is root-owned 0755 and
# is fine). Returns 0 only when the whole chain passes.
dir_is_trusted() {
    local path=$1 expect=$2 leaf=1 entry mode owner

    while :; do
        entry=$(realpath -m -- "$path") || return 1
        [[ -e $entry ]] || return 1
        read -r owner mode < <(stat -c '%u %a' -- "$entry" 2>/dev/null) || return 1
        if (( leaf )); then
            (( (8#$mode & 022) == 0 )) || return 1
            [[ $owner == "$expect" ]] || return 1
            leaf=0
        else
            # A sticky world-writable ancestor (the standard /tmp and /var/tmp)
            # cannot be used to swap our own entry, so it stays acceptable.
            (( (8#$mode & 022) == 0 )) || (( (8#$mode & 01000) != 0 )) || return 1
        fi
        [[ $entry == / ]] && return 0
        path=$(dirname -- "$entry")
    done
}

# The helpers run from this directory. Candidates follow the standards: an
# explicit override, then the conventional location for root, then $TMPDIR and
# /var/tmp, and only as a last resort the per-user cache. The first candidate
# that passes can_exec_in() wins, but only if the candidate also passes
# dir_is_trusted() for the account running the gate: the leaf belongs to that
# account and nothing on the way is writable by someone else, which by
# construction rules out /tmp and /var/tmp. The directory is created with
# mkdir -p only - an existing one is used as it is.
init_work_dir() {
    local candidate
    local -a candidates=()

    if [[ -z $WORK_DIR ]]; then
        (( EUID == 0 )) && candidates+=(/var/lib/nvdriver-scanout)
        candidates+=("${TMPDIR:-/tmp}/nvdriver-scanout" /var/tmp/nvdriver-scanout \
                     "$HOME/.cache/nvdriver-scanout")
        for candidate in "${candidates[@]}"; do
            mkdir -p -- "$candidate" 2>/dev/null || continue
            dir_is_trusted "$candidate" "$EUID" || continue
            if can_exec_in "$candidate"; then
                WORK_DIR=$candidate
                break
            fi
        done
        [[ -n $WORK_DIR ]] ||
            die "no directory under $TMPDIR, /var/tmp or $HOME allows execution; set NV_RS_SCANOUT_WORK" 1
    fi
    WORK_DIR=$(realpath -m -- "$WORK_DIR") || die "cannot resolve $WORK_DIR" 1
    mkdir -p "$WORK_DIR" || die "cannot create $WORK_DIR" 1
    # An explicit override is used as given, but the gate may not execute from a
    # tree another account can write to, so it is refused rather than silently
    # changed. Under root the leaf must belong to root; otherwise it must belong
    # to the account that is running the gate.
    if ! dir_is_trusted "$WORK_DIR" "$EUID"; then
        die "$WORK_DIR is writable by another account or not owned by the account running the gate; the helpers cannot be executed from it" 5
    fi
    # One log directory per run, and one that no second run can name: a shared
    # directory let a later run publish the previous run's stage1.log and
    # verdict.txt, so a run that failed before stage 1 could report an earlier
    # pass. A timestamp repeats for two runs started in the same second, so the
    # directory is allocated by the kernel instead.
    mkdir -p -- "$WORK_DIR/runs" || die "cannot create $WORK_DIR/runs" 1
    LOG_DIR=$(mktemp -d -- "$WORK_DIR/runs/run-XXXXXXXX") ||
        die "cannot create a run directory under $WORK_DIR/runs" 1
    RUN_ID=${LOG_DIR##*/}
    # The staging area lives in the run's own log directory: a shared one let a
    # second run publish, or delete, the copy the first one had just staged.
    STAGE_DIR=$LOG_DIR/publish
    mkdir -p "$STAGE_DIR" ||
        die "cannot create $LOG_DIR" 1
}

# The report path is chosen by the caller, so it is only ever used as a leaf: it
# must not be /, must not sit inside the work directory (that is where the
# helpers are executed from) and must not contain it either. An existing entry
# has to be a plain directory; a symlink there would redirect the published
# evidence somewhere else.
init_report_dir() {
    local raw

    if [[ -z $REPORT_DIR ]]; then
        # RUN_ID already carries the run- prefix of the directory mktemp made.
        REPORT_DIR=${SCANOUT_REPORT_ROOT:-$HOME/nvdriver-scanout}/$RUN_ID
    fi
    raw=$REPORT_DIR
    # realpath -m resolves an existing symlink, so the leaf is also tested as it
    # was given: otherwise the plain-directory test below would always pass on a
    # path the caller had already pointed at another tree.
    [[ ! -L $raw ]] ||
        die "$raw is a symlink; the report path must be a plain directory" 5
    REPORT_DIR=$(realpath -m -- "$raw") || die "cannot resolve $raw" 1
    [[ $REPORT_DIR != / ]] || die "--report must not be /" 5
    case $REPORT_DIR/ in
        "$WORK_DIR"/*)  die "--report must not be inside $WORK_DIR" 5 ;;
    esac
    case $WORK_DIR/ in
        "$REPORT_DIR"/*) die "--report must not contain $WORK_DIR" 5 ;;
    esac
    if [[ -e $REPORT_DIR ]]; then
        # A plain directory only: a file or a device node at this path would be
        # replaced by the published copy instead of receiving it.
        [[ -d $REPORT_DIR ]] ||
            die "$REPORT_DIR exists but is not a plain directory" 5
    else
        mkdir -p -- "$REPORT_DIR" || die "cannot create $REPORT_DIR" 1
    fi
    # The approvals above describe one directory. Publishing re-opens the path
    # for every file, and a component replaced in the meantime would send the
    # copy somewhere else, so the identity is recorded here and compared before
    # each publication.
    REPORT_ID=$(stat -c '%d:%i' -- "$REPORT_DIR" 2>/dev/null) ||
        die "cannot identify $REPORT_DIR" 1
    # Two runs may name the same explicit --report directory and both pass the
    # checks below before either writes anything; the directory is therefore
    # claimed with mkdir, which is atomic, and the claim is taken before the
    # freshness check so a second run cannot slip files in between the two. A
    # leftover claim after a killed run is reported with the path to remove.
    CLAIM_TOKEN=$$-${RANDOM:-0}-${RANDOM:-0}
    mkdir -- "$REPORT_DIR/.lock" 2>/dev/null ||
        die "$REPORT_DIR is claimed by another run (remove $REPORT_DIR/.lock if no run is publishing into it)" 5
    printf '%s\n' "$CLAIM_TOKEN" >"$REPORT_DIR/.lock/token" 2>/dev/null || true
    # The claim is the only thing this script creates in the caller's directory,
    # so releasing it on every exit path cannot undo anything else: a run that
    # dies before it publishes must not leave the directory unusable. This trap
    # covers the window before the run installs its own exit trap, which releases
    # the claim through publish_all().
    trap release_report EXIT
    # Checked under the claim, so a concurrent run cannot slip its files in
    # between the claim and this loop. Artifacts of an earlier run are refused
    # instead of being overwritten one file at a time: a run that fails before it
    # writes anything would otherwise leave the previous verdict in place, and the
    # directory would read as a pass this run never produced. Any artifact counts,
    # not just the verdict, because a retry that inherits a stale log would
    # publish a report assembled from two runs.
    for artifact in "${ARTIFACTS[@]}"; do
        [[ ! -e $REPORT_DIR/$artifact ]] ||
            die "$REPORT_DIR already holds $artifact from an earlier run; use a fresh --report directory" 5
    done
}

# Copy a log into the user-visible report directory without ever writing through
# what lives there: the copy is made inside this run's staging directory and
# moved into place, and rename(2) replaces a symlink instead of following it.
publish() {
    # $1 is spelled out in every assignment on purpose: a name declared earlier in
    # the same `local` statement is still unset when the later ones are expanded,
    # and `set -u` turns that into a fatal error.
    local src=$LOG_DIR/$1 dst=$REPORT_DIR/$1 staged=$STAGE_DIR/$1

    [[ -e $src ]] || return 0
    # The directory approved at setup is the only one this run may write into.
    [[ $(stat -c '%d:%i' -- "$REPORT_DIR" 2>/dev/null) == "$REPORT_ID" ]] || return 1
    cp -f -- "$src" "$staged" || return 1
    chmod 0644 "$staged" 2>/dev/null || true
    mv -fT -- "$staged" "$dst" || return 1
}

# Release the claim taken in init_report_dir(), including when publication
# failed: the directory is left with whatever landed in it, and the next run
# refuses it because those artifacts are still there.
release_report() {
    local token=""

    [[ -n $REPORT_DIR && -d $REPORT_DIR/.lock ]] || return 0
    token=$(cat -- "$REPORT_DIR/.lock/token" 2>/dev/null) || token=""
    # Its own claim only: the directory may have been replaced and claimed by a
    # later run, whose claim must survive this one.
    if [[ -n $CLAIM_TOKEN && $token == "$CLAIM_TOKEN" ]]; then
        rm -f -- "$REPORT_DIR/.lock/token" 2>/dev/null
        rmdir -- "$REPORT_DIR/.lock" 2>/dev/null
    elif [[ -d $REPORT_DIR/.lock ]]; then
        say "  note: $REPORT_DIR/.lock now belongs to another run; its claim is left alone"
    fi
    return 0
}

# What landed has to be what this run produced: every artifact that exists in the
# log directory is present in the report with the same size. A copy that went
# through a path replaced after the identity check would fail this.
report_complete() {
    local f list=("$@")

    [[ $(stat -c '%d:%i' -- "$REPORT_DIR" 2>/dev/null) == "$REPORT_ID" ]] || return 1
    ((${#list[@]})) || list=("${ARTIFACTS[@]}")
    for f in "${list[@]}"; do
        [[ -e $LOG_DIR/$f ]] || continue
        [[ -e $REPORT_DIR/$f ]] || return 1
        [[ $(stat -c '%s' -- "$REPORT_DIR/$f" 2>/dev/null) == \
           $(stat -c '%s' -- "$LOG_DIR/$f" 2>/dev/null) ]] || return 1
    done
}

# The copies are the evidence, so a publication failure is a failed run even when
# the gate itself passed: the caller turns the count into an exit status.
publish_all() {
    local f failed=0

    [[ -n $REPORT_DIR && -d $LOG_DIR ]] || return 0
    # A report directory that disappeared, or whose mount went away, must not
    # turn into a successful run with no evidence behind it.
    if [[ ! -d $REPORT_DIR ]]; then
        printf '%s could not be published: %s is not a directory any more\n' \
            "every report file" "$REPORT_DIR" >"$WORK_DIR/last-publish-error" 2>/dev/null || true
        return 1
    fi
    # Same directory as the one approved at setup, not just the same name.
    if [[ $(stat -c '%d:%i' -- "$REPORT_DIR" 2>/dev/null) != "$REPORT_ID" ]]; then
        printf '%s could not be published: %s is no longer the directory this run approved\n' \
            "every report file" "$REPORT_DIR" >"$WORK_DIR/last-publish-error" 2>/dev/null || true
        release_report
        return 1
    fi
    # The verdict is the one file that must not exist before the evidence it
    # summarises: it is published last, and only after every supporting copy went
    # through and checked out. A report that lost a log reads as incomplete
    # instead of as a pass.
    local -a support=()
    for f in "${ARTIFACTS[@]}"; do
        [[ $f == verdict.txt ]] || support+=("$f")
    done
    for f in "${support[@]}"; do
        publish "$f" || failed=$((failed + 1))
    done
    if (( failed )); then
        # stderr is already closed by the time this runs, so the reason has to
        # land in the work directory; the caller turns the count into an exit code.
        printf '%s report file(s) could not be published into %s\n' \
            "$failed" "$REPORT_DIR" >"$WORK_DIR/last-publish-error" 2>/dev/null || true
        release_report
        return 1
    fi
    if ! report_complete "${support[@]}"; then
        printf '%s could not be published: %s does not hold the logs this run produced\n' \
            "every report file" "$REPORT_DIR" >"$WORK_DIR/last-publish-error" 2>/dev/null || true
        release_report
        return 1
    fi
    if ! publish verdict.txt; then
        printf '%s could not be published: the verdict did not reach %s\n' \
            "verdict.txt" "$REPORT_DIR" >"$WORK_DIR/last-publish-error" 2>/dev/null || true
        release_report
        return 1
    fi
    # The last move is the one that could still have gone through a replaced
    # path, so the directory and its contents are checked once more before the
    # run is allowed to call the publication a success.
    if ! report_complete; then
        printf '%s could not be published: %s no longer holds what this run produced\n' \
            "every report file" "$REPORT_DIR" >"$WORK_DIR/last-publish-error" 2>/dev/null || true
        release_report
        return 1
    fi
    release_report
    return 0
}

# The only thing left to do at the end of a run, pass or fail: finish the copy of
# the transcript and publish it. No host state is touched, because none was.
finish() {
    local rc=$?

    # Nothing is printed after this point: closing the pipe lets tee flush what
    # it still holds, so the report copy is the whole transcript rather than the
    # part written when the copy was taken.
    exec 1>&- 2>&-
    if [[ -n ${TEE_PID:-} ]]; then
        wait "$TEE_PID" 2>/dev/null || true
    else
        sleep 0.2
    fi
    publish_all || rc=1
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

# Bounded values are validated as text before any arithmetic touches them.
check_uint --frames "$FRAMES" 1 10000
FRAMES=$((10#$FRAMES))
check_uint --hold-ms "$HOLD_MS" 0 600000
HOLD_MS=$((10#$HOLD_MS))
[[ -z $CONNECTOR || $CONNECTOR =~ ^[A-Za-z0-9_-]{1,32}$ ]] ||
    die "--connector must be a connector name such as HDMI-A-1" 5

init_work_dir
init_report_dir

# This run writes into $LOG_DIR only; the copies reach $REPORT_DIR through
# publish() at the end of the run.
exec > >(tee -a "$LOG_DIR/report.txt") 2>&1
# The consumer of the transcript is a child of this shell; waiting for it is what
# makes the published report the whole run and not the part read so far.
TEE_PID=$!

trap finish EXIT
trap 'exit 143' INT TERM

hdr "scanout-retest"
say "kernel:    $(uname -r)"
say "report:    $REPORT_DIR"
say "work:      $WORK_DIR"
say "connector: ${CONNECTOR:-auto}"
say "stage:     $([[ $PROBE_ONLY == 1 ]] && echo probe || echo '1 (KMS modeset and page flips)')"
say "host:      not modified by this run (driver already loaded)"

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

# The gate never substitutes a card: with a second DRM device present, an
# arbitrary /dev/dri/cardN would be tested instead of ours and prove nothing.
CARD=$(find_card) ||
    die "no DRM card is owned by nvidia_rs (cards: $(cards_desc)); the driver must already be loaded and bound - build and install it first (make modules_install, then load the module, or install.sh), this gate never loads it" 4
say "  card: $CARD (virtual_display=$(cat /sys/module/nvidia_rs_modeset/parameters/virtual_display 2>/dev/null || printf '?'))"

# The flip stage replaces whatever scanout the card is driving, so a compositor
# that still holds the node would lose the display to this test and be repainted
# only when it next commits. Its clients are listed by debugfs; when that node is
# unreadable the run only warns, because the kernel log still shows whether the
# commits landed.
if (( ! PROBE_ONLY )); then
    drm_clients=/sys/kernel/debug/dri/${CARD##*/card}/clients
    if [[ -r $drm_clients ]]; then
        # The listing prints a header line even when nothing is attached, and
        # its columns are padded, so a command name may hold a space of its own.
        # Rows are therefore counted by dropping the header on its first word and
        # keeping every non-empty line that follows, rather than by the position
        # of the pid field.
        holders=$(awk 'NR == 1 && $1 == "command" { next } NF { n++ } END { print n + 0 }' \
                      "$drm_clients" 2>/dev/null) || holders=""
        if [[ -z $holders ]]; then
            say "  note: cannot count the clients of $CARD, assuming the display is free"
        elif (( holders > 0 )); then
            die "$CARD is held by ${holders} userspace client(s) ($drm_clients); stop the compositor or run with --probe-only" 4
        fi
    else
        say "  note: cannot list the clients of $CARD, assuming the display is free"
    fi
fi

# ------------------------------------------------------------------- probe ---
if (( PROBE_ONLY )); then
    hdr "probe: raw NV0073 display mask"
    PROBE_BIN=$WORK_DIR/nv_conn_probe
    # The probe only needs the UAPI drm headers; it does not link libdrm.
    gcc -O2 -Wall -Wextra -o "$PROBE_BIN" "$TOOLS_DIR/nv_conn_probe.c" \
        2>"$LOG_DIR/probe-build.log" ||
        die "nv_conn_probe build failed, see $LOG_DIR/probe-build.log" 5
    timeout 30 "$PROBE_BIN" --card "$CARD" 2>&1 | tee "$LOG_DIR/probe-mask.txt"
    prc=${PIPESTATUS[0]}
    if (( prc != 0 )); then
        printf 'probe=fail\n' >>"$LOG_DIR/verdict.txt"
        die "display-mask probe failed (exit $prc), see probe-mask.txt in the report" 1
    fi
    printf 'probe=pass\n' >>"$LOG_DIR/verdict.txt"
    hdr "probe-only: done"
    say "verdict:   $REPORT_DIR/verdict.txt"
    exit 0
fi

# ------------------------------------------------------------------ stage 1 ---
hdr "stage 1: KMS modeset and page flips"
HELPER=$WORK_DIR/kms-scanout
# shellcheck disable=SC2046
gcc -O2 -Wall -Wextra -o "$HELPER" "$TOOLS_DIR/kms-scanout.c" \
    $(pkg-config --cflags --libs libdrm) 2>"$LOG_DIR/build.log" ||
    die "kms-scanout build failed, see $LOG_DIR/build.log" 5

# The connector dump and the flips are bounded separately: a helper that hangs
# while enumerating must not consume the flip budget, and vice versa.
if ! timeout 30 "$HELPER" --card "$CARD" --list >"$LOG_DIR/connectors.txt" 2>&1; then
    die "connector enumeration failed or timed out, see $LOG_DIR/connectors.txt" 5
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

# debugfs names the card by its minor, so read the state of this card and not of
# whatever happens to sit at dri/0; a missing node is not a failure.
drm_state=/sys/kernel/debug/dri/${CARD##*/card}/state
if [[ -r $drm_state ]]; then
    cat -- "$drm_state" >"$LOG_DIR/drm-state.txt" 2>/dev/null || true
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
