#!/bin/sh
# Swaps the laptop GPU to the stock NVIDIA open modules, records userspace ioctls, swaps back.
#
#   sh tools/ioctl_capture/capture_stock.sh swap      # unload nvidia_rs, load stock nvidia + nvidia-uvm
#   sh tools/ioctl_capture/capture_stock.sh run NAME -- CMD...   # record CMD into <artifact-root>/NAME.jsonl (+ .stdout/.stderr/.verdict)
#   sh tools/ioctl_capture/capture_stock.sh restore   # unload stock, reload nvidia_rs via dev_reload.sh
#
# NV_CAPTURE_LIBRARY_PATH overrides the workload library path after CAPTURE_SUDO.
# Use only trusted library directories, especially for privileged captures.
# NV_CAPTURE_ROOT selects the artifact root for this invocation; it defaults to
# captures/.  The preload library is always built in a private run directory
# under this checkout's trusted captures/.build tree, never under an
# operator-selected artifact root.
# Needs the stock modules built for the running kernel (STOCK_SRC, default
# ../nvidia-open-620.73.04/kernel-open) and the user's explicit approval for the swap.
# Never reset the GPU or reboot from here. A command that times out is a stop signal.
set -u
# Raw captures contain unmasked RM payloads and machine identifiers.  Keep all
# newly created capture artifacts private even when the caller's umask is
# permissive.
umask 077
unset LD_PRELOAD
cd "$(dirname "$0")/../.." || exit 2
repo_root=$(pwd)
STOCK_SRC=${STOCK_SRC:-$repo_root/../nvidia-open-620.73.04/kernel-open}

# Preserve the configured artifact root byte-for-byte; command substitution
# would silently remove a trailing newline and could route artifacts elsewhere.
configured_root=${NV_CAPTURE_ROOT:-captures}
case "$configured_root" in
/*) CAPTURE_ROOT=$configured_root ;;
*) CAPTURE_ROOT=$repo_root/$configured_root ;;
esac
BUILD_ROOT=$repo_root/captures/.build
SHIM_DIR=

secure_capture_file() { # restrict an existing capture artifact without changing its contents
    if [ -L "$1" ]; then
        echo "refusing symlink capture file '$1'" >&2
        exit 2
    fi
    [ -e "$1" ] || return 0
    [ -f "$1" ] || { echo "refusing non-regular capture file '$1'" >&2; exit 2; }
    chmod 600 "$1" || { echo "cannot secure capture file '$1'" >&2; exit 2; }
}

private_capture_file() { # create/truncate one capture artifact and restrict its mode
    secure_capture_file "$1"
    : > "$1" || { echo "cannot create capture file '$1'" >&2; exit 2; }
    secure_capture_file "$1"
}

capture_failure_present() { # 0=present, 1=absent, 2=unreadable
    if [ ! -r "$failure_log" ] || [ ! -r "$staged_stderr" ]; then
        return 2
    fi
    [ -s "$failure_log" ] && return 0
    grep -q '^capture failure phase=' "$staged_stderr"
    status=$?
    [ "$status" -eq 1 ] && return 1
    [ "$status" -eq 0 ] && return 0
    return 2
}

publish_capture_file() { # copy one staged artifact through the pinned output directory
    python3 tools/ioctl_capture/capture_fs.py publish \
        "$1" "$2" "$out_dir_dev" "$out_dir_ino"
}

bounded() { # bounded SECONDS CMD...: run, report and fail if it does not return in time
    t=$1; shift
    "$@" &
    pid=$!
    i=0
    while kill -0 "$pid" 2>/dev/null && [ "$i" -lt "$t" ]; do sleep 1; i=$((i + 1)); done
    if kill -0 "$pid" 2>/dev/null; then
        echo "'$*' did not return after ${t}s (pid $pid left running); stopping here."
        return 1
    fi
    wait "$pid"
}

record_count() { # validate wc output before trimming its formatting
    count_raw=$(wc -l < "$1") || return 1
    case "$count_raw" in
    ""|*[!0-9\ ]*) return 1 ;;
    esac
    printf '%s' "$count_raw" | tr -d ' '
}

validate_fork_log() { # 0=malformed, 1=valid, 2=unreadable
    if [ ! -r "$fork_log" ]; then
        return 2
    fi
    grep -Ev '^(fork pid=[0-9][0-9]*|fork pending parent=[0-9][0-9]*|fork complete parent=[0-9][0-9]*|fork failed parent=[0-9][0-9]*)$' "$fork_log" >/dev/null 2>&1
    status=$?
    [ "$status" -eq 0 ] && return 0
    [ "$status" -eq 1 ] && return 1
    return 2
}

refresh_fork_pids() { # add every fork record currently visible to the tracked set
    fork_pending_count=$(grep -Ec '^fork pending parent=[0-9][0-9]*$' "$fork_log" || true)
    fork_child_count=$(grep -Ec '^fork pid=[0-9][0-9]*$' "$fork_log" || true)
    fork_failed_count=$(grep -Ec '^fork failed parent=[0-9][0-9]*$' "$fork_log" || true)
    latest_fork_pids=$(sed -n 's/^fork pid=\([0-9][0-9]*\)$/\1/p' "$fork_log")
    for fork_pid in $latest_fork_pids; do
        case " $tracked_fork_pids " in
        *" $fork_pid "*) ;;
        *) tracked_fork_pids="$tracked_fork_pids $fork_pid" ;;
        esac
    done
}

process_group_state() { # set group_state to alive, exited, or unknown for one PGID
    group_state=unknown
    [ -n "$process_group" ] || { group_state=exited; return 1; }
    group_output=$(kill -0 -"$process_group" 2>&1)
    group_status=$?
    if [ "$group_status" -eq 0 ]; then
        group_state=alive
        return 0
    fi
    case "$group_output" in
    *"No such process"*|*"no such process"*) group_state=exited; return 1 ;;
    esac
    return 2
}

pid_is_running() { # set pid_state to running, exited, or unknown for one PID
    pid=$1
    pid_state=unknown
    if [ -r "/proc/$pid/stat" ]; then
        if IFS= read -r proc_stat < "/proc/$pid/stat"; then
            proc_state=${proc_stat##*) }
            proc_state=${proc_state%% *}
            case "$proc_state" in
            Z|X) pid_state=exited; return 1 ;;
            *) pid_state=running; return 0 ;;
            esac
        fi
    fi
    kill_output=$(kill -0 "$pid" 2>&1)
    kill_status=$?
    if [ "$kill_status" -eq 0 ]; then
        pid_state=running
        return 0
    fi
    case "$kill_output" in
    *"No such process"*|*"no such process"*) pid_state=exited; return 1 ;;
    *) pid_state=unknown; return 2 ;;
    esac
}

case "${1:-}" in
swap)
    [ "$#" -eq 1 ] || { echo "usage: $0 swap"; exit 2; }
    # Opt-in: the swap unbinds a GPU from nvidia_rs and loads the stock modules. Name the one device.
    CAPTURE_BDF=${NV_RS_CAPTURE_BDF:-}
    case "$CAPTURE_BDF" in
    [0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f].[0-7]) ;;
    *) echo "refusing: set NV_RS_CAPTURE_BDF=<domain:bus:dev.fn> (lowercase hex, the one GPU the swap may unbind)"; exit 2 ;;
    esac
    [ -d "/sys/bus/pci/devices/$CAPTURE_BDF" ] || { echo "refusing: PCI device $CAPTURE_BDF does not exist"; exit 2; }
    for d in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ -e "$d" ] || continue
        [ "${d##*/}" = "$CAPTURE_BDF" ] || { echo "refusing: nvidia_rs is also bound to ${d##*/}"; exit 2; }
    done
    [ ! -f tools/dev_health.sh ] || sh tools/dev_health.sh pre || exit 1
    for m in nvidia.ko nvidia-uvm.ko; do
        [ -f "$STOCK_SRC/$m" ] || { echo "missing $STOCK_SRC/$m"; exit 2; }
    done
    sudo systemctl stop nvidia-persistenced 2>/dev/null
    for d in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ -e "$d" ] || continue
        bounded 60 sh -c 'printf "%s\n" "$1" | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind >/dev/null' _ "${d##*/}" || exit 1
    done
    for m in nvidia_rs nvidia_uvm nvidia; do
        [ -e "/sys/module/$m" ] || continue
        bounded 90 sudo rmmod "$m" || exit 1
    done
    bounded 120 sudo insmod "$STOCK_SRC/nvidia.ko" || exit 1
    bounded 60 sudo insmod "$STOCK_SRC/nvidia-uvm.ko" || exit 1
    sleep 2
    ls -l /dev/nvidia* && cat /proc/driver/nvidia/version
    ;;
run)
    [ "$#" -ge 2 ] || { echo "usage: $0 run NAME -- CMD..."; exit 2; }
    name=$2; shift 2
    [ "${1:-}" = "--" ] && shift
    case "$name" in
    ""|/*|*/|..|../*|*/..|*/../*|*[![:alnum:]._/-]*)
        echo "invalid capture name: $name"; exit 2 ;;
    esac
    [ "$#" -gt 0 ] || { echo "missing command for capture '$name'"; exit 2; }
    mkdir -p "$CAPTURE_ROOT" "$BUILD_ROOT"
    capture_uid=$(id -u) || exit 2
    python3 tools/ioctl_capture/capture_fs.py validate-root \
        "$CAPTURE_ROOT" "$capture_uid" || exit 2
    SHIM_DIR=$(mktemp -d "$BUILD_ROOT/run.XXXXXX") || {
        echo "could not create a private preload build directory" >&2
        exit 2
    }
    cleanup_build() {
        if [ -n "$SHIM_DIR" ]; then
            rm -rf "$SHIM_DIR"
        fi
    }
    trap cleanup_build 0
    trap 'exit 129' 1
    trap 'exit 130' 2
    trap 'exit 143' 15
    chmod 700 "$SHIM_DIR" || exit 2
    case "$SHIM_DIR" in
    *:*|*[[:space:]]*|*\$*)
        echo "loader-incompatible capture build path: $SHIM_DIR" >&2
        echo "the checkout path must contain no whitespace, colon, or dollar sign" >&2
        exit 2 ;;
    esac
    gcc -shared -fPIC -O1 -pthread -o "$SHIM_DIR/nv_ioctl_capture.so" tools/ioctl_capture/nv_ioctl_capture.c -ldl || exit 2
    out=$CAPTURE_ROOT/$name.jsonl
    stdout=$CAPTURE_ROOT/$name.stdout
    stderr=$CAPTURE_ROOT/$name.stderr
    verdict=$CAPTURE_ROOT/$name.verdict
    case "$out" in
    */*)
        out_dir=${out%/*}
        [ -n "$out_dir" ] || out_dir=/
        ;;
    *) out_dir=. ;;
    esac
    mkdir -p "$out_dir" || {
        echo "cannot create capture artifact directory '$out_dir'" >&2
        exit 2
    }
    python3 tools/ioctl_capture/capture_fs.py validate-root \
        "$out_dir" "$capture_uid" || exit 2
    out_dir_identity=$(python3 tools/ioctl_capture/capture_fs.py \
        directory-identity "$out_dir" "$capture_uid") || exit 2
    out_dir_dev=${out_dir_identity%% *}
    out_dir_ino=${out_dir_identity##* }
    case "$out_dir_dev" in
    ""|*[!0-9]*)
        echo "could not identify the pinned capture output directory" >&2
        exit 2
        ;;
    esac
    case "$out_dir_ino" in
    ""|*[!0-9]*)
        echo "could not identify the pinned capture output directory" >&2
        exit 2
        ;;
    esac
    # Tighten any existing artifacts without truncating them.  A preflight
    # refusal below must preserve the previous diagnostics.
    secure_capture_file "$out"
    secure_capture_file "$stdout"
    secure_capture_file "$stderr"
    secure_capture_file "$verdict"
    # CAPTURE_SUDO=sudo is needed against nvidia_rs when dev mode makes the nodes root-only.
    if [ -n "${CAPTURE_SUDO:-}" ]; then
        if ! ${CAPTURE_SUDO} true; then
            echo "CAPTURE_SUDO (${CAPTURE_SUDO}) failed; refusing to run capture" >&2
            exit 1
        fi
    fi
    timeout_s=${CAPTURE_TIMEOUT:-120}
    case "$timeout_s" in
    ""|*[!0-9]*)
        echo "invalid CAPTURE_TIMEOUT=$timeout_s (expected positive integer seconds)" >&2
        exit 2 ;;
    esac
    if printf '%s\n' "$timeout_s" | grep -Eq '^0+$'; then
        echo "invalid CAPTURE_TIMEOUT=$timeout_s (expected positive integer seconds)" >&2
        exit 2
    fi
    for required_command in cmp flock grep python3 sed sha256sum timeout tr wc; do
        command -v "$required_command" >/dev/null 2>&1 || {
            echo "$required_command is required for a digest-bound capture" >&2
            exit 2
        }
    done
    # Use one destination lock namespace per invoking user, independent of the
    # caller's HOME and shared by every checkout.  The digest names the
    # canonical destination, so two checkouts cannot publish it concurrently.
    lock_path=$(python3 tools/ioctl_capture/capture_fs.py lock-path \
        "$out" "$capture_uid") || exit 2
    [ -n "$lock_path" ] || exit 2
    exec 8>>"$lock_path" || exit 2
    flock -n 8 || {
        echo "another capture is already using this destination; refusing to overlap" >&2
        exit 2
    }
    [ "/proc/$$/fd/8" -ef "$lock_path" ] || {
        echo "capture lock file was replaced; refusing a split lock" >&2
        exit 2
    }
    # Every invocation stages into a unique private directory.  Late writers
    # can only mutate that staged inode; publication copies a stable snapshot.
    run_base=$CAPTURE_ROOT/.capture-run.$$
    run_dir=$run_base
    run_counter=0
    while ! mkdir "$run_dir" 2>/dev/null; do
        run_counter=$((run_counter + 1))
        [ "$run_counter" -le 100 ] || {
            echo "could not create a unique private capture run directory" >&2
            exit 2
        }
        run_dir=$run_base.$run_counter
    done
    chmod 700 "$run_dir" || exit 2
    run_id=$(python3 -c 'import secrets; print(secrets.token_hex(16))') || exit 2
    staged_out=$run_dir/transcript.jsonl
    staged_stdout=$run_dir/stdout
    staged_stderr=$run_dir/stderr
    staged_verdict=$run_dir/verdict
    capture_status=$run_dir/status
    failure_log=$run_dir/failure
    fork_log=$run_dir/forks
    private_capture_file "$staged_out"
    private_capture_file "$staged_stdout"
    private_capture_file "$staged_stderr"
    private_capture_file "$staged_verdict"
    private_capture_file "$failure_log"
    private_capture_file "$fork_log"
    echo "capture run evidence: $run_dir" >&2
    # Invalidate any predecessor success before the workload can start.  A
    # recapture must not leave the old transcript/verdict pair acceptable.
    if printf '%s\n' \
        'exit=125 records=0 capture=failed sha256=0000000000000000000000000000000000000000000000000000000000000000' \
        > "$staged_verdict" && chmod 600 "$staged_verdict" && \
       publish_capture_file "$staged_verdict" "$verdict"; then
        :
    else
        echo "could not invalidate the previous capture verdict; refusing to start the workload" >&2
        exit 2
    fi
    # Open the run-level failure and fork channels inside the optional elevated
    # context through a validated run-directory descriptor, then run the exact
    # workload argv under a descendant-tracking supervisor.  The timeout
    # supervisor and launcher never load the shim.
    sigpipe_disposition=$(python3 - "/proc/$$/status" <<'PY'
import signal
import sys

with open(sys.argv[1], encoding="ascii") as handle:
    for line in handle:
        if line.startswith("SigIgn:"):
            ignored = int(line.split()[1], 16)
            print("ignore" if ignored & (1 << (signal.SIGPIPE - 1)) else "default")
            break
    else:
        raise SystemExit("could not determine the inherited SIGPIPE disposition")
PY
    ) || exit 2
    set -- python3 tools/ioctl_capture/capture_fs.py launch \
        "$run_dir" "$capture_uid" "$SHIM_DIR/nv_ioctl_capture.so" \
        "$staged_out" "$capture_status" "${NV_CAPTURE_PCI_BUS_ID:-}" \
        "${NV_CAPTURE_LIBRARY_PATH:-}" "$run_id" "$sigpipe_disposition" "$@"
    # shellcheck disable=SC2086
    ${CAPTURE_SUDO:-} timeout -k 5 -- "$timeout_s" "$@" 8>&- \
        > "$staged_stdout" 2> "$staged_stderr"
    rc=$?
    verdict_status=0
    capture_result=complete
    process_group=
    if [ -r "$run_dir/process-group" ]; then
        IFS= read -r process_group < "$run_dir/process-group" || true
    fi
    case "$process_group" in
    ""|*[!0-9]*)
        verdict_status=2
        capture_result=failed
        echo "capture could not identify the workload process group" >&2
        ;;
    esac
    descendants_state=
    if [ -r "$run_dir/descendants" ]; then
        IFS= read -r descendants_state < "$run_dir/descendants" || true
    fi
    if [ "$descendants_state" != "exited" ]; then
        verdict_status=2
        capture_result=failed
        echo "capture could not prove that all workload descendants exited" >&2
    fi
    capture_failure_present
    failure_status=$?
    if [ "$failure_status" -eq 0 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture writer reported an internal failure" >&2
    elif [ "$failure_status" -eq 2 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture failure channel could not be read" >&2
    fi
    validate_fork_log
    fork_log_status=$?
    if [ "$fork_log_status" -eq 0 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture fork log is malformed" >&2
    elif [ "$fork_log_status" -eq 2 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture fork log could not be read" >&2
    fi
    # A forked child is registered in the fork channel before it can write.
    # Require every such child to exit before certifying the staged snapshot.
    tracked_fork_pids=
    fork_wait=0
    fork_needs_wait=1
    while [ "$fork_needs_wait" -eq 1 ] && [ "$fork_wait" -lt 20 ]; do
        refresh_fork_pids
        fork_needs_wait=0
        if [ $((fork_child_count + fork_failed_count)) -lt "$fork_pending_count" ]; then
            fork_needs_wait=1
        fi
        process_group_state
        group_status=$?
        if [ "$group_status" -ne 1 ]; then
            fork_needs_wait=1
        fi
        for child_pid in $tracked_fork_pids; do
            pid_is_running "$child_pid"
            case "$pid_state" in
            running|unknown) fork_needs_wait=1 ;;
            esac
        done
        [ "$fork_needs_wait" -eq 0 ] && break
        sleep 0.05
        fork_wait=$((fork_wait + 1))
    done
    # Refresh once more so a descendant registered during the wait is included.
    refresh_fork_pids
    validate_fork_log
    fork_log_status=$?
    if [ "$fork_log_status" -eq 0 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture fork log is malformed" >&2
    elif [ "$fork_log_status" -eq 2 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture fork log could not be read" >&2
    fi
    if [ $((fork_child_count + fork_failed_count)) -lt "$fork_pending_count" ]; then
        verdict_status=2
        capture_result=failed
        echo "capture could not prove that every forked writer registered" >&2
    fi
    process_group_state
    group_status=$?
    if [ "$group_status" -eq 0 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture workload process group is still running" >&2
    elif [ "$group_status" -eq 2 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture could not prove that the workload process group exited" >&2
    fi
    remaining_fork_pids=
    unknown_fork_pids=
    for child_pid in $tracked_fork_pids; do
        pid_is_running "$child_pid"
        case "$pid_state" in
        running) remaining_fork_pids="$remaining_fork_pids $child_pid" ;;
        unknown) unknown_fork_pids="$unknown_fork_pids $child_pid" ;;
        esac
    done
    if [ -n "$remaining_fork_pids" ]; then
        verdict_status=2
        capture_result=failed
        echo "capture workload left a descendant running" >&2
    fi
    if [ -n "$unknown_fork_pids" ]; then
        verdict_status=2
        capture_result=failed
        echo "capture could not prove that a recorded descendant exited" >&2
    fi
    for outstanding_marker in "$run_dir"/.outstanding.*; do
        [ -e "$outstanding_marker" ] || continue
        verdict_status=2
        capture_result=failed
        echo "capture left an outstanding ioctl marker" >&2
        break
    done
    # A descendant can report an internal failure while it is quiescing, so
    # check the run-level channel again before accepting any writer set.
    capture_failure_present
    failure_status=$?
    if [ "$failure_status" -eq 0 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture writer reported an internal failure" >&2
    elif [ "$failure_status" -eq 2 ]; then
        verdict_status=2
        capture_result=failed
        echo "capture failure channel could not be read" >&2
    fi
    started_count=0
    done_count=0
    for started in "$capture_status".started.*; do
        [ -f "$started" ] || continue
        started_count=$((started_count + 1))
        writer_key=${started##*.started.}
        case "$writer_key" in
        *.*) ;;
        *)
            verdict_status=2
            capture_result=failed
            echo "capture writer registration has an invalid identity" >&2
            continue
            ;;
        esac
        writer_pid=${writer_key%%.*}
        writer_instance=${writer_key#*.}
        done_file=$capture_status.done.$writer_key
        case "$writer_pid" in
        ""|*[!0-9]*)
            verdict_status=2
            capture_result=failed
            echo "capture writer registration has an invalid PID" >&2
            continue
            ;;
        esac
        case "$writer_instance" in
        ""|*[!0-9a-zA-Z_-]*)
            verdict_status=2
            capture_result=failed
            echo "capture writer registration has an invalid instance" >&2
            continue
            ;;
        esac
        if ! printf 'started pid=%s instance=%s\n' "$writer_pid" "$writer_instance" | cmp -s - "$started" || \
           ! printf 'complete=1 pid=%s instance=%s\n' "$writer_pid" "$writer_instance" | cmp -s - "$done_file"; then
            verdict_status=2
            capture_result=failed
            echo "capture writer $writer_pid did not complete its transcript" >&2
        fi
    done
    for done_file in "$capture_status".done.*; do
        [ -f "$done_file" ] || continue
        done_count=$((done_count + 1))
    done
    if [ "$started_count" -eq 0 ]; then
        verdict_status=2
        capture_result=failed
        echo "no capture writer registered" >&2
    elif [ "$done_count" -ne "$started_count" ]; then
        verdict_status=2
        capture_result=failed
        echo "capture writer completion records do not match" >&2
    fi
    staged_records=$(record_count "$staged_out") || {
        staged_records=0
        verdict_status=2
        capture_result=failed
        echo "could not validate the staged capture record count" >&2
    }
    staged_digest=
    if staged_digest_line=$(sha256sum < "$staged_out" 2>/dev/null); then
        staged_digest=${staged_digest_line%% *}
        case "$staged_digest" in
        ""|*[!0-9a-f]*)
            staged_digest=
            verdict_status=2
            capture_result=failed
            echo "could not validate the staged capture digest" >&2
            ;;
        esac
        [ "${#staged_digest}" -eq 64 ] || {
            staged_digest=
            verdict_status=2
            capture_result=failed
            echo "could not validate the staged capture digest" >&2
        }
    else
        verdict_status=2
        capture_result=failed
        echo "could not hash the staged capture transcript" >&2
    fi
    # Invalidate any previous success verdict before replacing its transcript.
    # If publication is interrupted, readers see capture=failed rather than
    # pairing new bytes with an older successful attempt.
    verdict_staged=0
    if printf 'exit=%s records=%s capture=failed sha256=%s\n' \
        "$rc" "$staged_records" "$staged_digest" > "$staged_verdict" && \
       chmod 600 "$staged_verdict"; then
        verdict_staged=1
    else
        verdict_status=2
        capture_result=failed
    fi
    verdict_invalidated=0
    if [ "$verdict_staged" -eq 1 ]; then
        if publish_capture_file "$staged_verdict" "$verdict"; then
            verdict_invalidated=1
        else
            verdict_status=2
            capture_result=failed
        fi
    fi
    if [ "$verdict_invalidated" -eq 1 ]; then
        publish_capture_file "$staged_out" "$out" || {
            verdict_status=2
            capture_result=failed
        }
        publish_capture_file "$staged_stdout" "$stdout" || {
            verdict_status=2
            capture_result=failed
        }
        publish_capture_file "$staged_stderr" "$stderr" || {
            verdict_status=2
            capture_result=failed
        }
    fi
    published_records=0
    transcript_sha256=unavailable
    if [ -f "$out" ]; then
        published_records=$(record_count "$out") || {
            published_records=0
            verdict_status=2
            capture_result=failed
            echo "could not validate the published capture record count" >&2
        }
        transcript_sha256=
        if published_digest_line=$(sha256sum < "$out" 2>/dev/null); then
            transcript_sha256=${published_digest_line%% *}
            case "$transcript_sha256" in
            ""|*[!0-9a-f]*) transcript_sha256= ;;
            esac
            if [ "${#transcript_sha256}" -ne 64 ]; then
                transcript_sha256=
            fi
        fi
        if [ -z "$transcript_sha256" ] || \
           [ "$published_records" != "$staged_records" ] || \
           [ "$transcript_sha256" != "$staged_digest" ]; then
            verdict_status=2
            capture_result=failed
            echo "published capture transcript differs from its staged snapshot" >&2
        fi
    else
        verdict_status=2
        capture_result=failed
    fi
    final_verdict_staged=0
    if printf 'exit=%s records=%s capture=%s sha256=%s\n' \
        "$rc" "$published_records" "$capture_result" "$transcript_sha256" \
        > "$staged_verdict" && chmod 600 "$staged_verdict"; then
        final_verdict_staged=1
    else
        verdict_status=2
        capture_result=failed
    fi
    if [ "$final_verdict_staged" -eq 1 ]; then
        if ! publish_capture_file "$staged_verdict" "$verdict"; then
            verdict_status=2
            capture_result=failed
            # The rename may have succeeded before a durability error. Replace
            # any installed success receipt with a failed one before returning.
            if printf 'exit=%s records=%s capture=failed sha256=%s\n' \
                "$rc" "$published_records" "$transcript_sha256" \
                > "$staged_verdict" && chmod 600 "$staged_verdict" && \
               publish_capture_file "$staged_verdict" "$verdict"; then
                :
            else
                echo "could not invalidate a verdict whose publication was uncertain" >&2
            fi
        fi
    fi
    if [ "$capture_result" != complete ]; then
        verdict_status=2
    fi
    if [ "$verdict_status" -ne 0 ]; then
        echo "could not persist a complete capture verdict" >&2
    fi
    echo "exit=$rc records=$published_records capture=$capture_result sha256=$transcript_sha256"
    # Keep launch failures (125/126/127), timeouts (124), and signal kills (>=128) fatal
    # even when NV_CAPTURE_ALLOW_WORKLOAD_FAIL=1 permits expected non-zero driver exits.
    # Propagate those statuses even if verdict persistence failed, so the caller
    # knows that workload-exit verification is required before changing modules.
    if [ "$rc" -eq 124 ] || [ "$rc" -eq 125 ] || [ "$rc" -eq 126 ] || [ "$rc" -eq 127 ] || [ "$rc" -ge 128 ]; then
        echo "capture launch/timeout/signal failure (exit=$rc); refusing to accept result" >&2
        exit "$rc"
    fi
    if [ "$verdict_status" -ne 0 ]; then
        exit "$verdict_status"
    fi
    if [ "${NV_CAPTURE_ALLOW_WORKLOAD_FAIL:-0}" = "1" ]; then
        if [ "$rc" -ne 0 ] && [ "$published_records" -eq 0 ]; then
            echo "capture exited non-zero ($rc) with 0 ioctl records; refusing to accept empty capture" >&2
            exit "$rc"
        fi
        exit 0
    fi
    exit "$rc"
    ;;
restore)
    [ "$#" -eq 1 ] || { echo "usage: $0 restore"; exit 2; }
    if [ -n "${NV_RS_CAPTURE_BDF:-}" ]; then
        case "$NV_RS_CAPTURE_BDF" in
        [0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f].[0-7]) ;;
        *) echo "refusing: invalid NV_RS_CAPTURE_BDF=$NV_RS_CAPTURE_BDF"; exit 2 ;;
        esac
    fi
    # Prepare memory on every restore, including retries with a loaded core.
    sync; sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches; echo 1 > /proc/sys/vm/compact_memory'
    # On a restore retry the replacement may already own the device aliases
    # and compatibility modules. Leave them intact if dev_reload refuses.
    if [ ! -e /sys/module/nvidia_rs ]; then
        for m in nvidia_uvm nvidia; do
            [ -e "/sys/module/$m" ] || continue
            bounded 120 sudo rmmod "$m" || exit 1
        done
        # nvidia-modprobe made real nodes (major != nvidia_rs's misc 10) that would shadow our symlinks.
        sudo rm -f /dev/nvidia-uvm /dev/nvidia-uvm-tools /dev/nvidiactl
        for n in /dev/nvidia[0-9]*; do
            [ -e "$n" ] || [ -L "$n" ] || continue
            sudo rm -f "$n"
        done
    fi
    reload_rc=0
    # Reloading nvidia_rs needs tools/dev_reload.sh (development-mode tooling, separate PR).
    if [ -f tools/dev_reload.sh ]; then
        NV_RS_DEV_RELOAD_BDF=${NV_RS_CAPTURE_BDF:-} sh tools/dev_reload.sh || reload_rc=$?
        # Only exit 3 confirms that this invocation reached replacement.
        if [ "$reload_rc" -ne 0 ] &&
           { [ "$reload_rc" -ne 3 ] ||
             [ "$(cat /sys/module/nvidia_rs/initstate 2>/dev/null)" != live ]; }; then
            exit "$reload_rc"
        fi
    else
        echo "stock modules unloaded; load nvidia_rs yourself (tools/dev_reload.sh is not in this tree)"
    fi
    # The failed-settle path skipped the post probe. Recheck passive safety
    # before replaying events, without opening a GPU node before device readiness.
    if [ "$reload_rc" -eq 3 ]; then
        sh tools/dev_health.sh pre || exit "$reload_rc"
    fi
    # A live replacement may still need these events after a failed settle.
    trigger_rc=0
    sudo udevadm trigger --action=add --subsystem-match=misc || trigger_rc=$?
    [ "$reload_rc" -eq 0 ] || exit "$reload_rc"
    exit "$trigger_rc"
    ;;
*)
    echo "usage: $0 swap | run NAME -- CMD... | restore"; exit 2 ;;
esac
