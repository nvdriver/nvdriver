#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# scanout-retest.sh - one display gate for the nvidia_rs clean-room driver.
#
# What it answers: on this tree, with the driver that is loaded right now, does
# an atomic modeset plus a run of page flips complete on a real connector? The
# oracle and validate_all tests cover RM/UVM controls; they cannot tell whether
# KMS puts pixels out, so this gate is the missing per-tree evidence.
#
# The gate never loads, unloads or rebinds a module, stops no service, kills no
# process and writes no host configuration. It takes over scanout on the chosen
# card for the duration of the flip stage, so run it after whatever owned the
# display was stopped, and expect a blank screen until that owner repaints.
#
# The verdict is deliberately narrow. Flips are confirmed by the driver's
# page-flip events, not by reading the display engine back, so a pass means
# "the driver completed the flips". A connector the driver fabricated because
# no physical output was found is reported as pass-virtual-only: it exercises
# the KMS path but never reaches a display engine. A connector with no EDID and
# no VIRTUAL type is not provably physical either and is reported as
# pass-connector-unknown, which exits nonzero. A commit the driver rejects while
# still delivering the event, which the shipped driver only logs as a
# rate-limited warning, is invisible here; that is a driver bug, not a gate
# result, and this script never claims more than it saw.
#
# Exit codes:
#   0  probe and flip stage passed with a complete kernel log window
#   1  a verdict failed, the log window could not back a pass, or the connector
#      was not provably physical
#   2  usage or host tooling problem
#   3  no card owned by the expected driver
#   4  probe failed (no connected connector with modes)
#   5  the helpers could not be built

set -uo pipefail
umask 077

PROG=${0##*/}
REPO_DIR=$(cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
TOOLS_DIR=$REPO_DIR/tools

CARD=""
EXPECT_DRIVER=nvidia_rs
CONNECTOR=""
FRAMES=120
HOLD_MS=5000
PROBE_ONLY=0
FORCE=0
WORK=""
WORK_DISPLAY=""
WORK_FD=""
WORK_NORMALIZED=""
WORK_EXPLICIT=0
CC=${CC:-cc}

usage() {
  cat <<EOF
usage: $PROG [options]

  --card PATH          DRM node to test (default: the card owned by --expect-driver)
  --expect-driver NAME driver the card must belong to (default: $EXPECT_DRIVER)
  --connector NAME     connector to drive, e.g. DP-1 (default: first connected one)
  --frames N           page flips to issue, N > 0 (default: $FRAMES)
  --hold-ms N          keep the test pattern up after the flips (default: $HOLD_MS)
  --probe-only         read-only connector and connector-ID probe, no modeset
  --work DIR           absolute, empty or missing directory for the helpers and
                       logs; must be private and exec-capable, no symlink
                       components, and no group/other-writable ancestor
                       (default: \${XDG_CACHE_HOME:-\$HOME/.cache}/nvdriver/scanout-gate/run.<random>)
  --force              run even when other processes hold the card open
  -h, --help           this text

Verdict lines go to stdout and to <work>/verdict.txt; the helpers, the raw
stage output and the kernel log window stay in <work>.
EOF
}

die() {
  local code=$1
  shift
  printf '%s: %s\n' "$PROG" "$*" >&2
  exit "$code"
}

while [ $# -gt 0 ]; do
  case $1 in
    --card) [ $# -ge 2 ] || die 2 "--card needs a value"; CARD=$2; shift 2 ;;
    --expect-driver) [ $# -ge 2 ] || die 2 "--expect-driver needs a value"; EXPECT_DRIVER=$2; shift 2 ;;
    --connector) [ $# -ge 2 ] || die 2 "--connector needs a value"; CONNECTOR=$2; shift 2 ;;
    --frames) [ $# -ge 2 ] || die 2 "--frames needs a value"; FRAMES=$2; shift 2 ;;
    --hold-ms) [ $# -ge 2 ] || die 2 "--hold-ms needs a value"; HOLD_MS=$2; shift 2 ;;
    --work) [ $# -ge 2 ] || die 2 "--work needs a value"; WORK=$2; WORK_EXPLICIT=1; shift 2 ;;
    --probe-only) PROBE_ONLY=1; shift ;;
    --force) FORCE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die 2 "unknown argument: $1" ;;
  esac
done

case $FRAMES in ''|*[!0-9]*) die 2 "--frames must be a number" ;; esac
[ "$FRAMES" -gt 0 ] || die 2 "--frames must be greater than zero"
case $HOLD_MS in ''|*[!0-9]*) die 2 "--hold-ms must be a number" ;; esac

# --- work directory -------------------------------------------------------
#
# The helpers are executed from here, so the directory must be canonical (no
# symlink in the path we exec through), owned by us, not writable by anybody
# else, and on a filesystem that allows execution. tmpfs mounted noexec is a
# real configuration, and a silent failure there looks like a broken build.
#
# The final directory is opened once and every later path goes through that
# descriptor: a parent renamed after validation can no longer redirect a root
# write or a helper execution to another inode.
check_work_path() {
  local dir=$1 create_missing=${2:-0} prefix= comp rest owner mode
  local -a parts=()
  local i last

  case $dir in
    /*) ;;
    *) die 2 "--work must be an absolute path: $dir" ;;
  esac

  # Normalize lexically before choosing the leaf: split on '/', dropping empty
  # and "." components. Reject ".." instead of collapsing it. Without this,
  # --work /tmp/work/. or /tmp/work// makes a sticky writable leaf look like
  # an ancestor and skips the leaf restriction.
  rest=${dir#/}
  while [ -n "$rest" ]; do
    comp=${rest%%/*}
    case $rest in
      */*) rest=${rest#*/} ;;
      *) rest= ;;
    esac
    case $comp in
      ''|.) continue ;;
      ..) die 2 "--work must not contain .. components: $dir" ;;
    esac
    parts+=("$comp")
  done

  last=$(( ${#parts[@]} - 1 ))
  for ((i = 0; i <= last; i++)); do
    comp=${parts[i]}
    prefix=$prefix/$comp
    [ -L "$prefix" ] && die 2 "--work path contains a symlink: $prefix"
    if [ ! -e "$prefix" ]; then
      if [ "$create_missing" -eq 1 ]; then
        mkdir -m 700 -- "$prefix" || die 2 "cannot create $prefix"
      else
        # Only the final component may be missing: creating a deeper path would
        # silently drop the rest and put the verdict in the wrong directory.
        [ "$i" -eq "$last" ] || die 2 "--work parent does not exist: $prefix"
        WORK_NORMALIZED=$prefix
        return 0
      fi
    fi
    [ -d "$prefix" ] || die 2 "$prefix is not a directory"
    # A directory owned by another unprivileged user can be swapped after this
    # check, so only the caller or root may own an ancestor.
    owner=$(stat -c %u -- "$prefix") || die 2 "cannot stat $prefix"
    if [ "$owner" != "$(id -u)" ] && [ "$owner" != 0 ]; then
      die 2 "--work ancestor $prefix is owned by uid $owner, not by $(id -u) or root"
    fi
    mode=$(stat -c %a -- "$prefix") || die 2 "cannot stat $prefix"
    # Sticky world-writable ancestors such as /tmp are allowed: the sticky bit
    # stops other users from renaming entries they do not own. A group/other
    # writable leaf is never allowed: sticky does not stop creation of new
    # entries between the emptiness check and chmod 700.
    if (( (0$mode & 022) != 0 )) &&
       { [ "$i" -eq "$last" ] || (( (0$mode & 01000) == 0 )); }; then
      die 2 "--work ancestor $prefix is writable by group or others (mode $mode)"
    fi
  done
  WORK_NORMALIZED=${prefix:-/}
}

prepare_work_dir() {
  local dir=$1 owner mode base

  if [ "$WORK_EXPLICIT" -eq 1 ]; then
    check_work_path "$dir" 0
    dir=$WORK_NORMALIZED
    if [ -e "$dir" ]; then
      [ -d "$dir" ] || die 2 "--work is not a directory: $dir"
      # Owner first: chmod before this check would let a root run change
      # another user's directory even when it then refuses to use it.
      owner=$(stat -c %u -- "$dir") || die 2 "cannot stat $dir"
      [ "$owner" = "$(id -u)" ] ||
        die 2 "$dir is owned by uid $owner, not by $(id -u); refusing to use it"
      [ -z "$(ls -A -- "$dir")" ] || die 2 "--work must be empty: $dir"
      chmod 700 -- "$dir" || die 2 "cannot make $dir private"
    else
      mkdir -m 700 -- "$dir" || die 2 "cannot create work directory: $dir"
    fi
  else
    base=${XDG_CACHE_HOME:-$HOME/.cache}/nvdriver/scanout-gate
    # The default cache walks the same ancestor checks as --work, creating
    # missing components one at a time with mode 0700 instead of mkdir -p.
    check_work_path "$base" 1
    dir=$(mktemp -d -- "$base/run.XXXXXX") ||
      die 2 "cannot create a work directory under $base"
  fi

  # Pin the directory first: everything below, including the probe and the
  # helpers, goes through this descriptor and cannot be redirected by renaming
  # the path. Owner and mode are rechecked through the descriptor.
  WORK_DISPLAY=$dir
  exec {WORK_FD}<"$dir" || die 2 "cannot pin work directory: $dir"
  WORK=/proc/self/fd/$WORK_FD
  owner=$(stat -Lc %u -- "$WORK") || die 2 "cannot stat $WORK"
  [ "$owner" = "$(id -u)" ] ||
    die 2 "$WORK_DISPLAY is owned by uid $owner, not by $(id -u); refusing to exec helpers from it"
  mode=$(stat -Lc %a -- "$WORK") || die 2 "cannot stat $WORK"
  if (( 0$mode & 022 )); then
    die 2 "$WORK_DISPLAY is writable by group or others (mode $mode); refusing to exec helpers from it"
  fi
  printf '#!/bin/sh\nexit 0\n' >"$WORK/.exec-probe" || die 2 "cannot write in $WORK_DISPLAY"
  chmod +x -- "$WORK/.exec-probe" || die 2 "cannot chmod in $WORK_DISPLAY"
  "$WORK/.exec-probe" 2>/dev/null || die 2 "$WORK_DISPLAY cannot execute files (noexec mount?)"
  rm -f -- "$WORK/.exec-probe"
  VERDICT_FILE=$WORK/verdict.txt
  : >"$VERDICT_FILE" || die 2 "cannot write $WORK_DISPLAY/verdict.txt"
}

say() {
  printf '%s\n' "$*" | tee -a "$VERDICT_FILE"
}

note() {
  printf '%s: %s\n' "$PROG" "$*" >&2
}

prepare_work_dir "${WORK:-}"

# --- card selection -------------------------------------------------------

driver_of() {
  local link=/sys/class/drm/${1##*/}/device/driver

  [ -e "$link" ] || return 1
  basename -- "$(readlink -f -- "$link")"
}

resolve_card() {
  local node canonical driver

  # helpers open $CARD, while driver_of() reads /sys/class/drm/<basename>.
  # Canonicalise first: an alias card0 -> card1 would otherwise be checked as
  # card0 and opened as card1, and holders would be matched against the alias.
  if [ -n "$CARD" ]; then
    [ -e "$CARD" ] || die 3 "no such DRM node: $CARD"
    canonical=$(readlink -f -- "$CARD") || die 3 "cannot resolve $CARD"
    [ -e "$canonical" ] || die 3 "no such DRM node: $CARD"
    driver=$(driver_of "$canonical") || die 3 "$canonical is not bound to any driver"
    [ "$driver" = "$EXPECT_DRIVER" ] ||
      die 3 "$canonical is owned by $driver, not by $EXPECT_DRIVER"
    CARD=$canonical
    CARD_DRIVER=$driver
    return 0
  fi
  for node in /dev/dri/card[0-9]*; do
    [ -e "$node" ] || continue
    canonical=$(readlink -f -- "$node") || continue
    [ -e "$canonical" ] || continue
    driver=$(driver_of "$canonical") || continue
    if [ "$driver" = "$EXPECT_DRIVER" ]; then
      CARD=$canonical
      CARD_DRIVER=$driver
      return 0
    fi
  done
  die 3 "no DRM card owned by $EXPECT_DRIVER (module not loaded, or it registered none)"
}

resolve_card

# --- DRM clients ----------------------------------------------------------
#
# Taking the card while a display server holds it means the flips land on a
# CRTC that another client is configuring, and the run says nothing about this
# driver. Any open file descriptor counts, including one kept after the client
# dropped master: DRM hands out master when nobody else has it, so a silent
# fd-holder is enough to make the evidence ambiguous.
drm_clients() {
  local node=$1
  : >"$WORK/proc-fds"
  : >"$WORK/proc-fds.err"
  # ls exits non-zero when any /proc/<pid>/fd vanishes or is unreadable. A
  # vanished process is harmless; an unreadable descriptor directory means the
  # scan is incomplete and cannot prove the card is free.
  LC_ALL=C ls -l /proc/[0-9]*/fd >"$WORK/proc-fds" 2>"$WORK/proc-fds.err" || true
  grep -Ev 'No such file or directory' "$WORK/proc-fds.err" \
    >"$WORK/proc-fds.err.filtered" || true
  if [ -s "$WORK/proc-fds.err.filtered" ]; then
    return 2
  fi
  awk -v node="$node" '
    /^\/proc\/[0-9]+\/fd:$/ { pid = $0; sub(/^\/proc\//, "", pid); sub(/\/fd:$/, "", pid); next }
    $NF == node { print pid }
  ' "$WORK/proc-fds" | sort -u | grep -vx "$$" || true
}

CLIENT_SCAN=ok
if ! CLIENTS=$(drm_clients "$CARD"); then
  CLIENT_SCAN=incomplete
  if [ "$FORCE" -eq 0 ]; then
    note "cannot inspect every /proc/<pid>/fd: $(head -n 1 "$WORK/proc-fds.err.filtered" 2>/dev/null)"
    die 2 "DRM client scan is incomplete; run as root (or pass --force to accept ambiguous evidence)"
  fi
  note "DRM client scan is incomplete; --force accepts ambiguous evidence"
fi
CLIENT_COUNT=$(printf '%s' "$CLIENTS" | grep -c . || true)
if [ "$CLIENT_COUNT" -gt 0 ] && [ "$FORCE" -eq 0 ]; then
  note "these processes hold $CARD open: $(printf '%s ' $CLIENTS)"
  die 2 "the card is in use; stop the owner first, or pass --force to accept ambiguous evidence"
fi

say "CARD $CARD driver=$CARD_DRIVER clients=$CLIENT_COUNT"
say "WORK $WORK_DISPLAY"
[ "$CLIENT_SCAN" = ok ] || say "CLIENTS scan=incomplete forced=1"
[ "$CLIENT_COUNT" -gt 0 ] && say "CLIENTS forced=1 pids=$(printf '%s ' $CLIENTS)"

# --- build helpers --------------------------------------------------------

command -v "$CC" >/dev/null || die 2 "no C compiler: $CC"
command -v pkg-config >/dev/null || die 2 "pkg-config not found"
pkg-config --exists libdrm || die 2 "libdrm development files not found"

: >"$WORK/build.log"
build_helper() {
  local src=$1 out=$2

  shift 2
  "$CC" -O2 -Wall -Wextra -o "$out" "$src" "$@" 2>>"$WORK/build.log" ||
    die 5 "cannot build $src (see $WORK/build.log)"
}

HELPER=$WORK/kms-scanout
PROBE=$WORK/nv_conn_probe

build_helper "$TOOLS_DIR/kms-scanout.c" "$HELPER" $(pkg-config --cflags --libs libdrm)
build_helper "$TOOLS_DIR/nv_conn_probe.c" "$PROBE" $(pkg-config --cflags libdrm)

# --- kernel log window ----------------------------------------------------
#
# An unanchored window is worthless: a ring-buffer wrap during the flips would
# silently truncate it and a failure logged before the wrap would vanish. The
# last line of the initial read is the anchor; if it is not still present after
# the run, the window is incomplete and no pass is claimed from it.
read_log() {
  dmesg >"$1" 2>/dev/null && [ -s "$1" ]
}

LOG_ANCHOR=""
if read_log "$WORK/dmesg.before"; then
  LOG_ANCHOR=$(tail -n 1 -- "$WORK/dmesg.before")
fi
[ -n "$LOG_ANCHOR" ] || note "kernel log not readable; the run cannot show a log window"

log_window() {
  LOG_STATE=unavailable
  LOG_ERRORS=0
  [ -n "$LOG_ANCHOR" ] || return 0
  read_log "$WORK/dmesg.after" || return 0
  if ! grep -Fxq -- "$LOG_ANCHOR" "$WORK/dmesg.after"; then
    LOG_STATE=incomplete
    return 0
  fi
  # The anchor is the last line of the initial read. tools/dmesg-window.awk
  # takes its FIRST occurrence: a later duplicate must not move the boundary
  # forward past an error, and a missing boundary must not widen the window to
  # the whole log. It reads the anchor through ENVIRON because awk -v decodes
  # backslash escapes in a kernel line.
  if ! LOG_ANCHOR="$LOG_ANCHOR" awk -f "$TOOLS_DIR/dmesg-window.awk" \
    "$WORK/dmesg.after" >"$WORK/dmesg.window"; then
    LOG_STATE=incomplete
    return 0
  fi
  LOG_STATE=complete
  LOG_ERRORS=$(grep -cE 'nvidia_rs[a-z_]*: .*(\*ERROR\*|[Rr]eject|[Ff]ail|[Tt]imeout)' \
    "$WORK/dmesg.window" 2>/dev/null)
  : "${LOG_ERRORS:=0}"
}

# --- probe ----------------------------------------------------------------

if "$HELPER" --card "$CARD" --list >"$WORK/probe.log" 2>&1; then
  CONNECTED=$(grep -cE '^CONNECTOR [^ ]+ connected modes=[1-9]' "$WORK/probe.log" || true)
else
  CONNECTED=0
fi
if [ "${CONNECTED:-0}" -eq 0 ]; then
  cat "$WORK/probe.log" >&2
  say "PROBE fail reason=no-connected-connector"
  say "VERDICT fail-probe"
  exit 4
fi
if [ -n "$CONNECTOR" ]; then
  PROBE_LINE=$(awk -v name="$CONNECTOR" '
    $1 == "CONNECTOR" && $2 == name && $3 == "connected" && $4 ~ /^modes=[1-9]/ { print; exit }
  ' "$WORK/probe.log")
else
  PROBE_LINE=$(grep -m 1 -E '^CONNECTOR [^ ]+ connected modes=[1-9]' "$WORK/probe.log")
fi
if [ -z "$PROBE_LINE" ]; then
  say "PROBE fail reason=connector-not-usable"
  say "VERDICT fail-probe"
  exit 4
fi
PROBE_CLASS=unknown
case $PROBE_LINE in
  *' class=physical') PROBE_CLASS=physical ;;
  *' class=virtual') PROBE_CLASS=virtual ;;
esac
say "PROBE ${PROBE_LINE#CONNECTOR }"
say "PROBE_CLASS $PROBE_CLASS"

# The connector-ID mask comes from the driver's own ioctl, so it is meaningful
# only while nvidia_rs owns the card: another driver's ioctl space would answer
# with whatever lives at that number. It enumerates connector IDs, including
# synthetic fallback IDs, and is not a raw hardware NV0073 mask.
if [ "$CARD_DRIVER" != nvidia_rs ]; then
  say "CONNECTOR_IDS not-applicable driver=$CARD_DRIVER"
elif "$PROBE" --card "$CARD" >"$WORK/display.log" 2>&1; then
  ENUM_MASK=$(grep -m 1 '^CONNECTOR_ID_MASK=' "$WORK/display.log" || true)
  ENUM_COUNT=$(grep -m 1 '^CONNECTOR_ID_COUNT=' "$WORK/display.log" || true)
  say "CONNECTOR_IDS ${ENUM_MASK:-mask=unparsed} ${ENUM_COUNT:-count=unparsed}"
else
  say "CONNECTOR_IDS unavailable"
fi
if [ "$PROBE_ONLY" -eq 1 ]; then
  log_window
  say "LOG $LOG_STATE errors=$LOG_ERRORS"
  say "VERDICT probe-ok"
  exit 0
fi

# --- flip stage -----------------------------------------------------------
#
# The helper runs in the background so a signal can be forwarded to it: with
# the pattern on the CRTC, the child is the only thing that can take it down,
# and a hold of a few seconds is long enough to be interrupted.
CHILD=""
INTERRUPTED=0
forward_signal() {
  INTERRUPTED=1
  if [ -n "$CHILD" ]; then
    kill -TERM "$CHILD" 2>/dev/null
    # Wait here so the helper's own teardown finishes before the common path
    # prints TEARDOWN/VERDICT. The outer wait may then return 127; the forced
    # STAGE_RC=7 below is the status that matters.
    wait "$CHILD" 2>/dev/null
    CHILD=""
  fi
  note "interrupt received; the helper was asked to remove the test pattern"
}
trap forward_signal INT TERM HUP

run_helper() {
  local rc pid

  "$@" >"$WORK/stage1.log" 2>&1 &
  pid=$!
  CHILD=$pid
  # A signal that arrived between the INTERRUPTED check and CHILD=$pid saw an
  # empty CHILD and could not forward TERM. Do it now, before waiting.
  if [ "$INTERRUPTED" -ne 0 ]; then
    kill -TERM "$pid" 2>/dev/null
  fi
  wait "$pid"
  rc=$?
  CHILD=""
  return "$rc"
}

STAGE_RC=0
CONNECTOR_ARGS=()
[ -n "$CONNECTOR" ] && CONNECTOR_ARGS=(--connector "$CONNECTOR")
if [ "$INTERRUPTED" -eq 0 ]; then
  run_helper "$HELPER" --card "$CARD" ${CONNECTOR_ARGS[@]+"${CONNECTOR_ARGS[@]}"} \
    --frames "$FRAMES" --hold-ms "$HOLD_MS" || STAGE_RC=$?
fi
# The handler no longer exits, so the common path below still prints TEARDOWN
# and VERDICT. Force the interrupted code even if the child died before it
# could report one.
if [ "$INTERRUPTED" -eq 1 ]; then
  STAGE_RC=7
fi
trap - INT TERM HUP

log_window

STAGE1=error
STAGE1_REASON="rc=$STAGE_RC"
case $STAGE_RC in
  0)
    if grep -q '^RESULT pass ' "$WORK/stage1.log"; then
      RESULT_LINE=$(grep -m 1 '^RESULT pass ' "$WORK/stage1.log")
      RESULT_CONNECTOR=$(printf '%s\n' "$RESULT_LINE" |
        sed -n 's/.* connector=\([^ ]*\).*/\1/p')
      RESULT_CLASS=$(printf '%s\n' "$RESULT_LINE" |
        sed -n 's/.* class=\([a-z][a-z]*\).*/\1/p')
      case $RESULT_CLASS in
        physical|virtual) ;;
        *) RESULT_CLASS=unknown ;;
      esac
      if [ -n "$CONNECTOR" ] && [ "$RESULT_CONNECTOR" != "$CONNECTOR" ]; then
        STAGE1=fail
        STAGE1_REASON="helper tested $RESULT_CONNECTOR, not requested $CONNECTOR"
      else
        case $RESULT_CLASS in
          physical) STAGE1=pass ;;
          virtual) STAGE1=pass-virtual-only ;;
          *) STAGE1=pass-connector-unknown ;;
        esac
        STAGE1_REASON=${RESULT_LINE#RESULT pass }
      fi
    else
      STAGE1=fail
      STAGE1_REASON="pass reported without a flip count"
    fi ;;
  2) STAGE1=fail; STAGE1_REASON="no usable connector or mode" ;;
  3) STAGE1=fail; STAGE1_REASON="atomic commit rejected" ;;
  4) STAGE1=fail; STAGE1_REASON="page-flip event timed out" ;;
  5) STAGE1_REASON="helper setup error" ;;
  6) STAGE1=fail; STAGE1_REASON="the test pattern could not be removed from the CRTC" ;;
  7) STAGE1=interrupted; STAGE1_REASON="interrupted by a signal" ;;
esac
say "STAGE1 $STAGE1 $STAGE1_REASON"
grep -E '^(TEARDOWN|RESULT) ' "$WORK/stage1.log" | sed 's/^/  /' | tee -a "$VERDICT_FILE"
say "LOG $LOG_STATE errors=$LOG_ERRORS"

# --- verdict --------------------------------------------------------------
#
# A pass needs a complete log window with no driver errors in it, because the
# helper cannot see a commit the driver rejected and quietly logged.
NON_PHYSICAL=0
case $STAGE1 in
  pass) ;;
  pass-virtual-only)
    # KMS accepts flips, but the connector is not a physical output: keep the
    # historical zero exit for the headless path, under its own verdict name.
    ;;
  pass-connector-unknown)
    # No EDID and no VIRTUAL type: not scanout evidence, so the named verdict
    # is also a nonzero exit.
    NON_PHYSICAL=1 ;;
  interrupted)
    say "VERDICT interrupted"
    exit 130 ;;
  *) say "VERDICT fail"; exit 1 ;;
esac
case $LOG_STATE in
  complete) ;;
  *) say "VERDICT ${STAGE1}-with-log-${LOG_STATE}"; exit 1 ;;
esac
if [ "$LOG_ERRORS" -gt 0 ]; then
  say "VERDICT fail-driver-errors"
  exit 1
fi
say "VERDICT $STAGE1"
[ "$NON_PHYSICAL" -eq 0 ] || exit 1
