#!/bin/sh
# The handoff's full validation list. Prints one PASS/FAIL/SKIP line per step; logs go
# to target/validate-logs/. A strict ledger failure stops before compilation.
# Exit status is nonzero if any step failed.
# Pass --offline (or NV_RS_SKIP_LIVE=1) to skip the host-kernel `run_live_control.py` step.
# Pass --jobs N (or NV_RS_VALIDATE_JOBS=N; 1 = strict sequential) and optional
# NV_RS_VALIDATE_HEAVY_JOBS=M to control parallelism. Defaults auto-scale to CPU and RAM.
_SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd) || exit 2
_SCRIPT_ABS="$_SCRIPT_DIR/${0##*/}"
cd "$_SCRIPT_DIR/.." || exit 2
unset _SCRIPT_DIR
export PATH="${HOME:+$HOME/.cargo/bin:}$PATH"
if [ "${_NV_RS_VALIDATE_PHASE:-}" != "offline" ]; then
SKIP_LIVE=${NV_RS_SKIP_LIVE:-0}
REQ_JOBS=${NV_RS_VALIDATE_JOBS:-}
REQ_JOBS_SET=0
REQ_HEAVY_JOBS=${NV_RS_VALIDATE_HEAVY_JOBS:-}
while [ $# -gt 0 ]; do
    case "$1" in
        --offline) SKIP_LIVE=1 ;;
        --jobs=*)
            REQ_JOBS=${1#--jobs=}
            REQ_JOBS_SET=1
            ;;
        --jobs|-j)
            if [ $# -lt 2 ]; then
                echo "missing value for $1" >&2
                exit 2
            fi
            shift
            REQ_JOBS=$1
            REQ_JOBS_SET=1
            ;;
        -j*)
            REQ_JOBS=${1#-j}
            REQ_JOBS_SET=1
            ;;
        -h|--help)
            echo "usage: $0 [--offline] [--jobs N]"
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 2
            ;;
    esac
    shift
done
case "$SKIP_LIVE" in
    0|1) ;;
    *) echo "invalid NV_RS_SKIP_LIVE=$SKIP_LIVE (expected 0 or 1)" >&2; exit 2 ;;
esac
validate_pos_int() {
    # Reject empty, non-digits, leading zeros, and 10+ digit values that could
    # overflow 32-bit/64-bit shell arithmetic.
    case "$2" in
        ''|*[!0-9]*|0*|??????????*)
            echo "invalid $1=$2 (expected positive integer <= 999999999)" >&2
            exit 2
            ;;
    esac
}
if [ "$REQ_JOBS_SET" = "1" ] || [ -n "$REQ_JOBS" ]; then
    validate_pos_int "NV_RS_VALIDATE_JOBS/--jobs" "$REQ_JOBS"
fi
if [ -n "$REQ_HEAVY_JOBS" ]; then
    validate_pos_int "NV_RS_VALIDATE_HEAVY_JOBS" "$REQ_HEAVY_JOBS"
fi

# Auto-size light and heavy concurrency pools from CPU count and available RAM
# (respecting cgroup v1/v2 memory limits when present) so smaller machines and
# containers do not OOM or swap-thrash concurrent LTO builds.
CPU_COUNT=$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)
case "$CPU_COUNT" in ''|*[!0-9]*|0*|??????????*) CPU_COUNT=1 ;; esac

_MEMINFO_PATH=${_NV_RS_PROC_MEMINFO:-/proc/meminfo}
_CGROUP_PATH=${_NV_RS_PROC_CGROUP:-/proc/self/cgroup}
_MOUNTINFO_PATH=${_NV_RS_PROC_MOUNTINFO:-/proc/self/mountinfo}

MEM_GIB=1
if [ -r "$_MEMINFO_PATH" ]; then
    _proc_gib=$(awk '
        /^MemAvailable:/ { has_a = 1; a = $2 }
        /^MemTotal:/ { has_t = 1; t = $2 }
        END {
            if (has_a) {
                g = int(a / 1048576)
                printf "%d", (g < 1 ? 1 : g)
            } else if (has_t && t > 0) {
                g = int(t / 1048576)
                printf "%d", (g < 1 ? 1 : g)
            }
        }
    ' "$_MEMINFO_PATH" 2>/dev/null || true)
    case "$_proc_gib" in ''|*[!0-9]*|0*|??????????*) ;; *) MEM_GIB=$_proc_gib ;; esac
    unset _proc_gib
fi

_AWK_UNESCAPE_MI='
function unescape_mi(s,    out, i, n, seq) {
    out = ""
    n = length(s)
    for (i = 1; i <= n; ) {
        if (substr(s, i, 1) == "\\" && i + 3 <= n) {
            seq = substr(s, i + 1, 3)
            if (seq == "040") { out = out " "; i += 4; continue }
            if (seq == "011") { out = out "\t"; i += 4; continue }
            if (seq == "012") { out = out "\n"; i += 4; continue }
            if (seq == "134") { out = out "\\"; i += 4; continue }
        }
        out = out substr(s, i, 1)
        i++
    }
    return out
}
'

_unescape_mi() {
    _um_val=$(_NV_MI_RAW="$1" awk "$_AWK_UNESCAPE_MI"'BEGIN { printf "%sx", unescape_mi(ENVIRON["_NV_MI_RAW"]) }' 2>/dev/null || printf '%sx' "$1")
    _um_val=${_um_val%x}
}

_apply_cg_chain() {
    _cg_mnt=$1
    _cg_root=$2
    _cg_rel=$3
    _cg_lim_f=$4
    _cg_use_f=$5
    _cg_rc=1
    if [ -n "$_cg_mnt" ] && [ -d "$_cg_mnt" ]; then
        if [ -n "$_cg_root" ] && [ "$_cg_root" != "/" ]; then
            case "$_cg_rel" in
                "$_cg_root") _cg_rel="" ;;
                "$_cg_root"/*) _cg_rel=${_cg_rel#"$_cg_root"} ;;
            esac
        fi
        _cg_rel=${_cg_rel#/}
        if [ -n "$_cg_rel" ] && [ -d "$_cg_mnt/$_cg_rel" ]; then
            _cg_cur="$_cg_mnt/$_cg_rel"
        else
            _cg_cur="$_cg_mnt"
        fi
        while :; do
            if [ -r "$_cg_cur/$_cg_lim_f" ]; then
                _cg_lim=$(cat "$_cg_cur/$_cg_lim_f" 2>/dev/null || true)
                [ -n "$_cg_lim" ] && _cg_rc=0
                case "$_cg_lim" in
                    ''|*[!0-9]*) ;;
                    *)
                        _cg_use=0
                        if [ -r "$_cg_cur/$_cg_use_f" ]; then
                            _cg_use_raw=$(cat "$_cg_cur/$_cg_use_f" 2>/dev/null || true)
                            case "$_cg_use_raw" in ''|*[!0-9]*) ;; *) _cg_use=$_cg_use_raw ;; esac
                            unset _cg_use_raw
                        fi
                        _cg_gib=$(awk -v lim="$_cg_lim" -v use="$_cg_use" 'BEGIN {
                            if (lim > 0 && lim < 1125899906842624) {
                                avail = lim - use
                                if (avail < 0) avail = 0
                                g = int(avail / 1073741824)
                                printf "%d", (g < 1 ? 1 : g)
                            }
                        }' 2>/dev/null || true)
                        case "$_cg_gib" in
                            ''|*[!0-9]*|0*|??????????*) ;;
                            *) [ "$_cg_gib" -lt "$MEM_GIB" ] && MEM_GIB=$_cg_gib ;;
                        esac
                        unset _cg_gib _cg_use
                        ;;
                esac
                unset _cg_lim
            fi
            [ "$_cg_cur" = "$_cg_mnt" ] && break
            _cg_next=${_cg_cur%/*}
            [ -n "$_cg_next" ] && [ "$_cg_next" != "$_cg_cur" ] || break
            _cg_cur=$_cg_next
        done
    fi
    unset _cg_mnt _cg_root _cg_rel _cg_lim_f _cg_use_f _cg_cur _cg_next
    return "$_cg_rc"
}

_apply_cg_mounts() {
    _cgm_list=$1
    _cgm_fallback=$2
    _cgm_rel=$3
    _cgm_lim_f=$4
    _cgm_use_f=$5
    _cgm_usable=0
    if [ -n "$_cgm_list" ]; then
        _cgm_nl='
'
        _cgm_tab=$(printf '\t')
        _cgm_rest="${_cgm_list}${_cgm_nl}"
        while [ -n "$_cgm_rest" ]; do
            _cgm_line=${_cgm_rest%%"$_cgm_nl"*}
            _cgm_rest=${_cgm_rest#*"$_cgm_nl"}
            [ -n "$_cgm_line" ] || continue
            _cgm_root_raw=${_cgm_line%%"$_cgm_tab"*}
            _cgm_mnt_raw=${_cgm_line#*"$_cgm_tab"}
            _unescape_mi "$_cgm_root_raw"; _cgm_root=$_um_val
            _unescape_mi "$_cgm_mnt_raw"; _cgm_mnt=$_um_val
            unset _um_val
            if _apply_cg_chain "$_cgm_mnt" "$_cgm_root" "$_cgm_rel" "$_cgm_lim_f" "$_cgm_use_f"; then
                _cgm_usable=1
            fi
        done
        unset _cgm_nl _cgm_tab _cgm_rest _cgm_line _cgm_root_raw _cgm_mnt_raw _cgm_root _cgm_mnt
    fi
    if [ "$_cgm_usable" = "0" ]; then
        _apply_cg_chain "$_cgm_fallback" "" "$_cgm_rel" "$_cgm_lim_f" "$_cgm_use_f" || true
    fi
    unset _cgm_list _cgm_fallback _cgm_rel _cgm_lim_f _cgm_use_f _cgm_usable
}

if [ -r "$_CGROUP_PATH" ]; then
    _cg2_rel=$(awk -F: '$1 == "0" && $2 == "" { sub(/^0::/, ""); print; exit }' "$_CGROUP_PATH" 2>/dev/null || true)
    if [ -n "$_cg2_rel" ]; then
        _cg2_mounts=$(_NV_CG_REL="$_cg2_rel" awk "$_AWK_UNESCAPE_MI"'
            BEGIN { rel = ENVIRON["_NV_CG_REL"] }
            {
                for (i = 7; i <= NF; i++) {
                    if ($i == "-") {
                        if ($(i + 1) == "cgroup2") {
                            r = unescape_mi($4)
                            if (r == "/" || rel == r || index(rel, r "/") == 1) {
                                print $4 "\t" $5
                            }
                        }
                        break
                    }
                }
            }
        ' "$_MOUNTINFO_PATH" 2>/dev/null || true)
        _apply_cg_mounts "$_cg2_mounts" "${_NV_RS_CG2_FALLBACK:-/sys/fs/cgroup}" "$_cg2_rel" memory.max memory.current
        unset _cg2_mounts
    fi
    _cg1_rel=$(awk -F: '
        $1 != "0" {
            n = split($2, c, ",")
            for (i = 1; i <= n; i++) {
                if (c[i] == "memory") {
                    p = $0
                    sub(/^[^:]*:[^:]*:/, "", p)
                    print p
                    exit
                }
            }
        }
    ' "$_CGROUP_PATH" 2>/dev/null || true)
    if [ -n "$_cg1_rel" ]; then
        _cg1_mounts=$(_NV_CG_REL="$_cg1_rel" awk "$_AWK_UNESCAPE_MI"'
            BEGIN { rel = ENVIRON["_NV_CG_REL"] }
            {
                for (i = 7; i <= NF; i++) {
                    if ($i == "-") {
                        if ($(i + 1) == "cgroup") {
                            n = split($(i + 3), o, ",")
                            for (j = 1; j <= n; j++) {
                                if (o[j] == "memory") {
                                    r = unescape_mi($4)
                                    if (r == "/" || rel == r || index(rel, r "/") == 1) {
                                        print $4 "\t" $5
                                    }
                                    break
                                }
                            }
                        }
                        break
                    }
                }
            }
        ' "$_MOUNTINFO_PATH" 2>/dev/null || true)
        _apply_cg_mounts "$_cg1_mounts" "${_NV_RS_CG1_FALLBACK:-/sys/fs/cgroup/memory}" "$_cg1_rel" memory.limit_in_bytes memory.usage_in_bytes
        unset _cg1_mounts
    fi
    unset _cg2_rel _cg1_rel
fi
unset _MEMINFO_PATH _CGROUP_PATH _MOUNTINFO_PATH _AWK_UNESCAPE_MI

if [ -n "$REQ_JOBS" ]; then
    JOBS=$REQ_JOBS
else
    JOBS=$CPU_COUNT
    [ "$JOBS" -gt 16 ] && JOBS=16
fi

GUEST_PARALLEL=0
_guest_mem_gib=0
if [ -z "${NV_RS_VM_RAM_MB:-}" ]; then
    _vm_ram_mb=1024
else
    _vm_ram_mb=$NV_RS_VM_RAM_MB
fi
# Only enable parallel guests when NV_RS_VM_RAM_MB is unset or a canonical
# positive integer matching run_guest.py's parsing; disable overlap and reserve
# conservatively otherwise so non-canonical forms like +4096 or 04096 cannot
# undercount memory.
case "$_vm_ram_mb" in
    ''|*[!0-9]*|0*|??????????*)
        _guest_mem_gib=$MEM_GIB
        ;;
    *)
        _guest_one_gib=$(( (_vm_ram_mb + 1023) / 1024 ))
        _guest_two_gib=$(( (_vm_ram_mb * 2 + 1023) / 1024 ))
        _guest_need_gib=$(( _guest_two_gib + 6 ))
        if [ "$JOBS" -ge 4 ] && [ "$MEM_GIB" -ge "$_guest_need_gib" ]; then
            GUEST_PARALLEL=1
            _guest_mem_gib=$_guest_two_gib
        else
            _guest_mem_gib=$_guest_one_gib
        fi
        unset _guest_one_gib _guest_two_gib _guest_need_gib
        ;;
esac
unset _vm_ram_mb

# Share one MEM_GIB budget between heavy builds and QEMU guests; compute the
# memory-based allowance first so NV_RS_VALIDATE_HEAVY_JOBS can only reduce it.
_heavy_mem_gib=$((MEM_GIB - _guest_mem_gib))
[ "$_heavy_mem_gib" -lt 1 ] && _heavy_mem_gib=1
_mem_heavy=$((_heavy_mem_gib / 4))
[ "$_mem_heavy" -lt 1 ] && _mem_heavy=1
if [ "$JOBS" -eq 1 ]; then
    HEAVY_JOBS=1
else
    _cpu_heavy=$((JOBS / 4))
    [ "$_cpu_heavy" -lt 1 ] && _cpu_heavy=1
    HEAVY_JOBS=$((_cpu_heavy < _mem_heavy ? _cpu_heavy : _mem_heavy))
    [ "$HEAVY_JOBS" -gt 5 ] && HEAVY_JOBS=5
    if [ -n "$REQ_HEAVY_JOBS" ]; then
        [ "$REQ_HEAVY_JOBS" -lt "$HEAVY_JOBS" ] && HEAVY_JOBS=$REQ_HEAVY_JOBS
        [ "$HEAVY_JOBS" -gt "$_mem_heavy" ] && HEAVY_JOBS=$_mem_heavy
    fi
    [ "$HEAVY_JOBS" -gt "$JOBS" ] && HEAVY_JOBS=$JOBS
    unset _cpu_heavy
fi
KBUILD_JOBS=$((JOBS / HEAVY_JOBS))
_mem_kbuild=$((_heavy_mem_gib / HEAVY_JOBS))
[ "$_mem_kbuild" -lt 1 ] && _mem_kbuild=1
[ "$KBUILD_JOBS" -gt "$_mem_kbuild" ] && KBUILD_JOBS=$_mem_kbuild
[ "$KBUILD_JOBS" -lt 1 ] && KBUILD_JOBS=1
[ "$KBUILD_JOBS" -gt 8 ] && KBUILD_JOBS=8
unset _guest_mem_gib _heavy_mem_gib _mem_heavy _mem_kbuild

LOGS=target/validate-logs; mkdir -p "$LOGS"; rc=0
_RUN_PID=$$
MODULES_OK="$LOGS/.modules.ok.$_RUN_PID"
OFFLINE_DONE="$LOGS/.offline.done.$_RUN_PID"
_WORKER_PGID_FILE="$LOGS/.worker.pgid.$_RUN_PID"
_WORKER_PGID_TMP="$_WORKER_PGID_FILE.tmp"
rm -f "$MODULES_OK" "$OFFLINE_DONE" "$_WORKER_PGID_FILE" "$_WORKER_PGID_TMP"

# Cap Cargo's internal parallelism when multiple heavy tracks or parallel guests
# may overlap (or when --jobs was explicitly given) unless the caller already
# set CARGO_BUILD_JOBS.
if [ -z "${CARGO_BUILD_JOBS:-}" ]; then
    if [ "$HEAVY_JOBS" -gt 1 ] || [ "$GUEST_PARALLEL" = "1" ] || [ "$REQ_JOBS_SET" = "1" ] || [ -n "$REQ_JOBS" ] || [ "$MEM_GIB" -lt 8 ]; then
        export CARGO_BUILD_JOBS="$KBUILD_JOBS"
    fi
fi
else
    LOGS=${_NV_RS_W_LOGS:?}
    JOBS=${_NV_RS_W_JOBS:?}
    HEAVY_JOBS=${_NV_RS_W_HEAVY_JOBS:?}
    KBUILD_JOBS=${_NV_RS_W_KBUILD_JOBS:?}
    GUEST_PARALLEL=${_NV_RS_W_GUEST_PARALLEL:?}
    MODULES_OK=${_NV_RS_W_MODULES_OK:?}
    OFFLINE_DONE=${_NV_RS_W_OFFLINE_DONE:?}
    _RUN_PID=${_NV_RS_W_RUN_PID:?}
    rc=0
    unset _NV_RS_W_LOGS _NV_RS_W_JOBS _NV_RS_W_HEAVY_JOBS _NV_RS_W_KBUILD_JOBS _NV_RS_W_GUEST_PARALLEL _NV_RS_W_MODULES_OK _NV_RS_W_OFFLINE_DONE _NV_RS_W_PGID_FILE _NV_RS_W_RUN_PID
fi

SEM_ACTIVE=0
SEM_DIR="$LOGS/.sem.$_RUN_PID"
open_semaphores() {
    if [ "$JOBS" -gt 1 ]; then
        rm -rf "$SEM_DIR"
        mkdir -p "$SEM_DIR" || exit 2
        if ! mkfifo "$SEM_DIR/heavy.fifo" "$SEM_DIR/light.fifo"; then
            rm -rf "$SEM_DIR"
            exit 2
        fi
        if ! command exec 7<>"$SEM_DIR/heavy.fifo" 8<>"$SEM_DIR/light.fifo"; then
            rm -rf "$SEM_DIR"
            exit 2
        fi
        rm -f "$SEM_DIR/heavy.fifo" "$SEM_DIR/light.fifo"
        rmdir "$SEM_DIR"
        SEM_ACTIVE=1
        # Cap token count well below the pipe buffer size so large --jobs never blocks pre-fill.
        _heavy_tokens=$HEAVY_JOBS; [ "$_heavy_tokens" -gt 16 ] && _heavy_tokens=16
        _light_tokens=$JOBS; [ "$_light_tokens" -gt 64 ] && _light_tokens=64
        _i=0
        while [ "$_i" -lt "$_heavy_tokens" ]; do printf '\n' >&7; _i=$((_i + 1)); done
        _i=0
        while [ "$_i" -lt "$_light_tokens" ]; do printf '\n' >&8; _i=$((_i + 1)); done
        unset _heavy_tokens _light_tokens _i
    fi
}

close_semaphores() {
    if [ "$SEM_ACTIVE" = "1" ]; then
        command exec 7>&- 8>&-
        SEM_ACTIVE=0
    fi
    rm -rf "$SEM_DIR"
}

get_pgid() {
    _gp_pid=$1
    _gp_res=""
    if [ -r "/proc/$_gp_pid/stat" ]; then
        _gp_res=$(awk '{ s=$0; sub(/^.*\) [^ ]+ [0-9-]+ /, "", s); split(s, a, " "); print a[1] }' "/proc/$_gp_pid/stat" 2>/dev/null || true)
    fi
    if [ -z "$_gp_res" ] && command -v ps >/dev/null 2>&1; then
        _gp_res=$(ps -o pgid= -p "$_gp_pid" 2>/dev/null | tr -d ' ' || true)
    fi
    printf '%s' "$_gp_res"
    unset _gp_pid _gp_res
}

_pid_alive() {
    _pa_p=$1
    _pa_rc=0
    if [ -r "/proc/$_pa_p/stat" ]; then
        _pa_st=$(awk '{ s=$0; sub(/^.*\) /, "", s); print substr(s, 1, 1) }' "/proc/$_pa_p/stat" 2>/dev/null || true)
        case "$_pa_st" in ''|Z|X) _pa_rc=1 ;; esac
    elif ! kill -0 "$_pa_p" 2>/dev/null; then
        _pa_rc=1
    elif command -v ps >/dev/null 2>&1; then
        _pa_st=$(ps -o stat= -p "$_pa_p" 2>/dev/null | tr -d ' ' || true)
        case "$_pa_st" in ''|Z*) _pa_rc=1 ;; esac
    fi
    unset _pa_p _pa_st
    return "$_pa_rc"
}

_ACTIVE_PID=""
_ACTIVE_IS_PGRP=0
_ACTIVE_IS_SUPERVISOR=0
_LAUNCHING=0
_PENDING_SIG=""
run_step_cmd() {
    _rsc_log=$1
    shift
    if [ "$SEM_ACTIVE" = "1" ]; then
        "$@" >"$_rsc_log" 2>&1 7>&- 8>&-
    else
        "$@" >"$_rsc_log" 2>&1
    fi
}

step() {
    _stp_name=$1
    shift
    if run_step_cmd "$LOGS/$_stp_name.log" "$@"; then
        echo "PASS $_stp_name"
        return 0
    else
        echo "FAIL $_stp_name (see $LOGS/$_stp_name.log)"
        rc=1
        return 1
    fi
}

optional_step() {
    _opt_name=$1
    shift
    run_step_cmd "$LOGS/$_opt_name.log" "$@"
    _opt_st=$?
    if [ "$_opt_st" -eq 0 ]; then
        echo "PASS $_opt_name"
        return 0
    elif [ "$_opt_st" -eq 2 ]; then
        echo "SKIP $_opt_name (see $LOGS/$_opt_name.log)"
        return 0
    else
        echo "FAIL $_opt_name (see $LOGS/$_opt_name.log)"
        rc=1
        return 1
    fi
}

skip_step() {
    echo "$2" >"$LOGS/$1.log"
    echo "SKIP $1 ($2)"
}

_run_with_sem() {
    _rws_pool=$1
    _rws_fn=$2
    shift 2
    if [ "$SEM_ACTIVE" = "1" ]; then
        if [ "$_rws_pool" = "heavy" ]; then
            IFS= read -r _sem_tok <&7 || return 1
            "$_rws_fn" "$@"
            _sem_st=$?
            printf '\n' >&7
        else
            IFS= read -r _sem_tok <&8 || return 1
            "$_rws_fn" "$@"
            _sem_st=$?
            printf '\n' >&8
        fi
        return "$_sem_st"
    fi
    "$_rws_fn" "$@"
}

run_heavy_step() { _run_with_sem heavy step "$@"; }
run_heavy_optional_step() { _run_with_sem heavy optional_step "$@"; }
run_light_step() { _run_with_sem light step "$@"; }
run_light_optional_step() { _run_with_sem light optional_step "$@"; }

HAS_HOST_RLIBS=0
[ -f tools/ensure_host_rlibs.py ] && HAS_HOST_RLIBS=1
OWNER_USES_HOST_RLIBS=0
if [ "$HAS_HOST_RLIBS" = "1" ] \
    && grep -q 'host_rlib_env\.sh' tools/test_gpu_firmware_owner.sh 2>/dev/null \
    && grep -q 'host_rlib_env\.sh' tools/test_lsf_image_owner.sh 2>/dev/null; then
    OWNER_USES_HOST_RLIBS=1
fi
HAS_KERNEL_RLIBS=0
grep -q '^rlibs:' src/nvidia/Makefile 2>/dev/null && HAS_KERNEL_RLIBS=1

HOST_FIXTURES="device_software software_manager timeout_runtime pf_software dma_bridge clock_store gpu_registry pci_bridge registry_bridge rom_capture_bridge system_memory_bridge thread_state_bridge wpr_shadow_owner"
OWNER_FIXTURES="gpu_firmware_owner lsf_image_owner"

_sub_pids=""
wait_sub_pids() {
    _ws_rc=0
    for _ws_p in $_sub_pids; do
        wait "$_ws_p" || _ws_rc=1
    done
    _sub_pids=""
    unset _ws_p
    return "$_ws_rc"
}

run_track_cargo() {
    _tc_rc=0
    run_heavy_step clippy cargo clippy --workspace --all-targets -- -D warnings || _tc_rc=1
    run_heavy_step test cargo test --workspace || _tc_rc=1
    # gp106_oracles invokes cargo test on nv-rs-core; serialize after workspace test
    # to avoid target/.cargo-lock contention and respect HEAVY_JOBS / CARGO_BUILD_JOBS.
    run_heavy_optional_step gp106_oracles bash tools/gp106/check.sh all || _tc_rc=1
    return "$_tc_rc"
}

run_track_host_fixtures() {
    _th_rc=0
    _sub_pids=""
    _th_rlib_dir=""
    _th_use_light=0
    _th_had_env=0
    _th_prev_env=""
    if [ "${NV_RS_HOST_RLIB_DIR+x}" = "x" ]; then
        _th_had_env=1
        _th_prev_env=$NV_RS_HOST_RLIB_DIR
    fi

    if [ "$HAS_HOST_RLIBS" = "1" ]; then
        # Capture ensure_host_rlibs.py stdout separately from stderr so compiler
        # warnings on stderr can never corrupt the parsed rlib directory path.
        _hr_out="$LOGS/.host_rlibs.out.$_RUN_PID"
        _hr_err="$LOGS/.host_rlibs.err.$_RUN_PID"
        _hr_st=0
        if [ "$SEM_ACTIVE" = "1" ]; then
            IFS= read -r _sem_tok <&7 || return 1
            python3 tools/ensure_host_rlibs.py >"$_hr_out" 2>"$_hr_err" 7>&- 8>&-
            _hr_st=$?
            printf '\n' >&7
        else
            python3 tools/ensure_host_rlibs.py >"$_hr_out" 2>"$_hr_err"
            _hr_st=$?
        fi
        cat "$_hr_err" "$_hr_out" >"$LOGS/host_rlibs.log" 2>/dev/null || true
        _th_rlib_dir=$(tail -n 1 "$_hr_out" 2>/dev/null || true)
        rm -f "$_hr_out" "$_hr_err"
        if [ "$_hr_st" -ne 0 ]; then
            echo "FAIL host_rlibs (see $LOGS/host_rlibs.log)"
            for _t in $HOST_FIXTURES native_compute; do
                skip_step "test_$_t" "host rlibs build failed"
            done
            if [ "$OWNER_USES_HOST_RLIBS" = "1" ]; then
                for _t in $OWNER_FIXTURES; do
                    skip_step "test_$_t" "host rlibs build failed"
                done
            fi
            _th_rc=1
        else
            echo "PASS host_rlibs"
            if [ -n "$_th_rlib_dir" ] \
                && [ -f "$_th_rlib_dir/libnv_rs_abi.rlib" ] \
                && [ -f "$_th_rlib_dir/libnv_rs_core.rlib" ]; then
                export NV_RS_HOST_RLIB_DIR="$_th_rlib_dir"
                _th_use_light=1
            else
                # Unset any foreign caller override and stay in the heavy pool so we
                # never launch unthrottled full compiles on missing/stubbed stdout.
                unset NV_RS_HOST_RLIB_DIR
            fi
        fi
    fi

    if [ "$_th_rc" -eq 0 ]; then
        if [ "$_th_use_light" = "1" ]; then
            _th_step=run_light_step
            _th_opt=run_light_optional_step
        else
            _th_step=run_heavy_step
            _th_opt=run_heavy_optional_step
        fi
        if [ "$SEM_ACTIVE" = "1" ]; then
            for _t in $HOST_FIXTURES; do
                ( "$_th_step" "test_$_t" sh "tools/test_$_t.sh" ) &
                _sub_pids="$_sub_pids $!"
            done
            ( "$_th_opt" test_native_compute sh tools/test_native_compute.sh ) &
            _sub_pids="$_sub_pids $!"
            if [ "$OWNER_USES_HOST_RLIBS" = "1" ] && [ "$_th_use_light" = "1" ]; then
                for _t in $OWNER_FIXTURES; do
                    ( run_light_step "test_$_t" bash "tools/test_$_t.sh" ) &
                    _sub_pids="$_sub_pids $!"
                done
            else
                for _t in $OWNER_FIXTURES; do
                    ( run_heavy_step "test_$_t" bash "tools/test_$_t.sh" ) &
                    _sub_pids="$_sub_pids $!"
                done
            fi
            wait_sub_pids || _th_rc=1
        else
            for _t in $HOST_FIXTURES; do
                "$_th_step" "test_$_t" sh "tools/test_$_t.sh" || _th_rc=1
            done
            "$_th_opt" test_native_compute sh tools/test_native_compute.sh || _th_rc=1
            for _t in $OWNER_FIXTURES; do
                "$_th_step" "test_$_t" bash "tools/test_$_t.sh" || _th_rc=1
            done
        fi
    elif [ "$OWNER_USES_HOST_RLIBS" != "1" ]; then
        # Cargo-based owner tests do not depend on host_rlibs; still run them.
        for _t in $OWNER_FIXTURES; do
            run_heavy_step "test_$_t" bash "tools/test_$_t.sh" || _th_rc=1
        done
    fi

    if [ "$_th_had_env" = "1" ]; then
        export NV_RS_HOST_RLIB_DIR="$_th_prev_env"
    else
        unset NV_RS_HOST_RLIB_DIR
    fi
    return "$_th_rc"
}

run_audit_and_codegen() {
    if run_heavy_step audit make -C src/nvidia audit-codegen; then
        run_light_step native_codegen python3 tools/check_native_codegen.py
        return $?
    fi
    skip_step native_codegen "audit build failed"
    return 1
}

_makeflags_has_jobs() {
    (
        set -f
        [ "$SEM_ACTIVE" = "1" ] && exec 7>&- 8>&-
        _mf_opts=${MAKEFLAGS:-}
        case " $_mf_opts " in *" -- "*) _mf_opts=${_mf_opts%%" -- "*} ;; esac
        _mf_first=1
        _mf_saw_job=0
        _mf_saw_js=0
        _mf_expect_num=0
        for _mf_tok in $_mf_opts; do
            if [ "$_mf_expect_num" = "1" ]; then
                _mf_expect_num=0
                case "$_mf_tok" in
                    *[!0-9]*|'') ;;
                    *[1-9]*)
                        _mf_saw_job=1
                        _mf_first=0
                        continue
                        ;;
                esac
            fi
            case "$_mf_tok" in
                --jobserver-auth=fifo:*|--jobserver-fds=fifo:*)
                    _mf_p=${_mf_tok#*=fifo:}
                    [ -p "$_mf_p" ] && [ -r "$_mf_p" ] && [ -w "$_mf_p" ] || exit 1
                    _mf_saw_js=1
                    ;;
                --jobserver-auth=*,*|--jobserver-fds=*,*)
                    _mf_fds=${_mf_tok#*=}
                    _mf_r=${_mf_fds%%,*}
                    _mf_w=${_mf_fds#*,}
                    case "$_mf_r:$_mf_w" in
                        ''|*[!0-9:]*|:*|*:) exit 1 ;;
                    esac
                    if [ -d /proc/self/fd ]; then
                        [ -p "/proc/self/fd/$_mf_r" ] && [ -r "/proc/self/fd/$_mf_r" ] \
                            && [ -p "/proc/self/fd/$_mf_w" ] && [ -w "/proc/self/fd/$_mf_w" ] || exit 1
                    else
                        eval ": <&$_mf_r >&$_mf_w" 2>/dev/null || exit 1
                    fi
                    _mf_saw_js=1
                    ;;
                --jobs=*)
                    _mf_n=${_mf_tok#--jobs=}
                    case "$_mf_n" in
                        *[!0-9]*|'') _mf_saw_job=0 ;;
                        *[1-9]*) _mf_saw_job=1 ;;
                        *) _mf_saw_job=0 ;;
                    esac
                    ;;
                --jobs|-j)
                    _mf_saw_job=0
                    _mf_expect_num=1
                    ;;
                -j*)
                    _mf_n=${_mf_tok#-j}
                    case "$_mf_n" in
                        *[!0-9]*|'') _mf_saw_job=0 ;;
                        *[1-9]*) _mf_saw_job=1 ;;
                        *) _mf_saw_job=0 ;;
                    esac
                    ;;
                *=*) ;;
                -[!CfIloW-]*j*)
                    case "$_mf_tok" in
                        -*[CfIloW]*) ;;
                        *)
                            _mf_n=${_mf_tok#*j}
                            case "$_mf_n" in
                                '') _mf_saw_job=0; _mf_expect_num=1 ;;
                                *[!0-9]*) _mf_saw_job=0 ;;
                                *[1-9]*) _mf_saw_job=1 ;;
                                *) _mf_saw_job=0 ;;
                            esac
                            ;;
                    esac
                    ;;
                -*) ;;
                *j*)
                    if [ "$_mf_first" = "1" ]; then
                        case "$_mf_tok" in
                            *[CfIloW]*) ;;
                            *)
                                _mf_n=${_mf_tok#*j}
                                case "$_mf_n" in
                                    '') _mf_saw_job=0; _mf_expect_num=1 ;;
                                    *[!0-9]*) _mf_saw_job=0 ;;
                                    *[1-9]*) _mf_saw_job=1 ;;
                                    *) _mf_saw_job=0 ;;
                                esac
                                ;;
                        esac
                    fi
                    ;;
            esac
            _mf_first=0
        done
        [ "$_mf_saw_job" = "1" ] || [ "$_mf_saw_js" = "1" ]
    )
}

_run_modules_step_body() {
    _rms_ok=0
    if [ "$JOBS" -eq 1 ] || ! _makeflags_has_jobs; then
        run_step_cmd "$LOGS/modules.log" make -j"$KBUILD_JOBS" modules && _rms_ok=1
    else
        run_step_cmd "$LOGS/modules.log" make modules && _rms_ok=1
    fi
    if [ "$_rms_ok" = "1" ]; then
        if ( : > "$MODULES_OK" ); then
            echo "PASS modules"
            return 0
        fi
        echo "error: unable to write $MODULES_OK" >&2
    fi
    echo "FAIL modules (see $LOGS/modules.log)"
    rc=1
    return 1
}

run_modules_step() {
    _run_with_sem heavy _run_modules_step_body
}

run_track_kernel() {
    _tk_rc=0
    _sub_pids=""
    if [ "$HAS_KERNEL_RLIBS" = "1" ]; then
        if ! run_heavy_step kernel_rlibs make -C src/nvidia rlibs; then
            skip_step modules "kernel rlibs build failed"
            skip_step audit "kernel rlibs build failed"
            skip_step native_codegen "kernel rlibs build failed"
            skip_step test_gpu_arch_codegen "kernel rlibs build failed"
            return 1
        fi
    fi
    # test_gpu_arch_codegen calls `make -C src/nvidia rlibs` (and links with
    # -C lto=fat), so run it before `modules` in the heavy pool just like the
    # sequential baseline so `modules` refreshes its own receipts before
    # evaluating the fixed host kernel archive.
    run_heavy_step test_gpu_arch_codegen sh tools/test_gpu_arch_codegen.sh || _tk_rc=1
    if [ "$SEM_ACTIVE" != "1" ]; then
        run_modules_step || _tk_rc=1
        run_audit_and_codegen || _tk_rc=1
        return "$_tk_rc"
    fi
    if [ "$HAS_KERNEL_RLIBS" = "1" ]; then
        ( run_modules_step ) &
        _sub_pids="$_sub_pids $!"
        ( run_audit_and_codegen ) &
        _sub_pids="$_sub_pids $!"
    else
        (
            _s_rc=0
            run_modules_step || _s_rc=1
            run_audit_and_codegen || _s_rc=1
            exit "$_s_rc"
        ) &
        _sub_pids="$_sub_pids $!"
    fi
    wait_sub_pids || _tk_rc=1
    return "$_tk_rc"
}

run_track_guest() {
    _tg_rc=0
    _sub_pids=""
    if [ "$JOBS" -eq 1 ] || [ -z "${NV_RS_KBUILD_JOBS:-}" ]; then
        export NV_RS_KBUILD_JOBS="$KBUILD_JOBS"
    fi
    if ! run_heavy_step guest_build sh tools/vm/build_guest_test.sh; then
        skip_step initramfs "guest build failed"
        skip_step guest "guest build failed"
        skip_step guest_iommu "guest build failed"
        skip_step result_gate "guest build failed"
        _tg_rc=1
    elif ! run_light_step initramfs sh tools/vm/build_initramfs.sh; then
        skip_step guest "initramfs build failed"
        skip_step guest_iommu "initramfs build failed"
        skip_step result_gate "initramfs build failed"
        _tg_rc=1
    else
        _tg_guests_ok=1
        if [ "$SEM_ACTIVE" = "1" ] && [ "$GUEST_PARALLEL" = "1" ]; then
            ( run_light_step guest python3 tools/vm/run_guest.py ) &
            _sub_pids="$_sub_pids $!"
            ( run_light_step guest_iommu python3 tools/vm/run_guest.py --iommu ) &
            _sub_pids="$_sub_pids $!"
            wait_sub_pids || _tg_guests_ok=0
        else
            # On low-memory hosts where parallel guests are disabled, run guests
            # through the heavy pool so a QEMU VM does not overlap a heavy build.
            run_heavy_step guest python3 tools/vm/run_guest.py || _tg_guests_ok=0
            run_heavy_step guest_iommu python3 tools/vm/run_guest.py --iommu || _tg_guests_ok=0
        fi
        if [ "$_tg_guests_ok" = "1" ]; then
            run_light_step result_gate python3 tests/vm/test_result_gate.py || _tg_rc=1
        else
            skip_step result_gate "guest run failed"
            _tg_rc=1
        fi
        unset _tg_guests_ok
    fi
    return "$_tg_rc"
}

run_track_light_misc() {
    _tm_rc=0
    _sub_pids=""

    spawn_light() {
        if [ "$SEM_ACTIVE" = "1" ]; then
            ( run_light_step "$@" ) &
            _sub_pids="$_sub_pids $!"
        else
            run_light_step "$@" || _tm_rc=1
        fi
    }
    spawn_light_opt() {
        if [ "$SEM_ACTIVE" = "1" ]; then
            ( run_light_optional_step "$@" ) &
            _sub_pids="$_sub_pids $!"
        else
            run_light_optional_step "$@" || _tm_rc=1
        fi
    }

    spawn_light fmt cargo fmt --all -- --check
    spawn_light dev_health_module_state python3 tests/offline/test_dev_health_module_state.py
    spawn_light generation_integration env NV_RS_VERIFY_GENERATION=1 python3 tests/offline/test_generation_integration.py
    spawn_light test_uninstall_unbind_order python3 tests/offline/test_uninstall_unbind_order.py
    spawn_light board_reference python3 tests/offline/test_board_reference.py
    spawn_light gsp_firmware_store python3 tests/offline/test_gsp_firmware_store.py
    spawn_light startup_provenance python3 tests/offline/test_startup_provenance.py
    spawn_light test_bind_dev_nodes python3 tests/offline/test_dev_loop_and_fw_extractor.py TestBindDevNodesArguments
    spawn_light ga10x_firmware_request python3 tools/test_ga10x_firmware_request.py src/nvidia/kernel/ga10x_gsp.rs src/nvidia/src/gpu/gsp_image.rs
    spawn_light gsp_radix3_adapter python3 tests/offline/test_gsp_radix3_adapter.py
    spawn_light ga10x_cmdq_push python3 tools/test_ga10x_cmdq_push.py src/nvidia/kernel/ga10x_gsp.rs src/nvidia/src/gpu/ga10x_gsp.rs
    spawn_light test_dev_reload python3 tests/offline/test_dev_loop_and_fw_extractor.py TestDevLoopScripts
    spawn_light test_selected_device_aliases python3 tests/offline/test_dev_loop_and_fw_extractor.py TestSelectedDeviceAliases
    spawn_light test_ioctl_capture python3 tests/offline/test_ioctl_capture.py
    spawn_light test_file_cleanup sh tools/test_file_cleanup.sh
    spawn_light test_kernel_make_flags python3 tests/offline/test_kernel_make_flags.py
    spawn_light test_kernel_module_gate python3 tests/kernel-module-gate/test_gate_cases.py
    spawn_light test_symbol_conformance python3 tests/kernel-module-gate/test_symbol_conformance.py
    spawn_light test_replay_uvm_status python3 tests/offline/test_replay_uvm_status.py
    spawn_light test_kernel_archive python3 tests/kernel-module-gate/test_kernel_archive.py
    spawn_light test_first_open_verdict python3 tests/first-open-verdict/test_runner.py
    spawn_light test_parity_ledger python3 tests/parity-ledger/test_ledger_integrity.py
    spawn_light composable_qualification python3 tests/offline/test_qualify_composable_hardware.py
    spawn_light qualification_assembly python3 tests/offline/test_assemble_qualification_evidence.py
    spawn_light build_receipt python3 tests/offline/test_build_receipt.py
    spawn_light qualification_cargo python3 tests/offline/test_qualification_cargo.py
    spawn_light evidence_json python3 tests/offline/test_evidence_json.py
    spawn_light ctrl_ext_commands python3 tools/check_ctrl_ext_commands.py
    spawn_light_opt gsp_620_headers python3 tools/oracle_gsp_620.py

    wait_sub_pids || _tm_rc=1
    return "$_tm_rc"
}

run_offline_tracks() {
    open_semaphores
    _offline_rc=0
    if [ "$SEM_ACTIVE" = "1" ]; then
        _sub_pids=""
        ( run_track_light_misc ) & _sub_pids="$_sub_pids $!"
        ( run_track_cargo ) & _sub_pids="$_sub_pids $!"
        ( run_track_host_fixtures ) & _sub_pids="$_sub_pids $!"
        ( run_heavy_step test_kernel_unit sh tools/test_kernel_unit.sh ) & _sub_pids="$_sub_pids $!"
        ( run_track_kernel ) & _sub_pids="$_sub_pids $!"
        ( run_track_guest ) & _sub_pids="$_sub_pids $!"
        wait_sub_pids || _offline_rc=1
    else
        run_track_light_misc || _offline_rc=1
        run_track_cargo || _offline_rc=1
        run_track_host_fixtures || _offline_rc=1
        run_heavy_step test_kernel_unit sh tools/test_kernel_unit.sh || _offline_rc=1
        run_track_kernel || _offline_rc=1
        run_track_guest || _offline_rc=1
    fi
    close_semaphores
    return "$_offline_rc"
}

run_offline_phase() {
    _stock_kmods_dir=${NV_RS_STOCK_KMODS_DIR:-target/stock-580-kmods}
    if [ -f "$_stock_kmods_dir/nvidia/nv-kernel.o_binary" ]; then
        step parity_ledger_strict python3 tools/build_parity_ledger.py --strict --check || return 1
    else
        skip_step parity_ledger_strict "stock 580.178.04 binaries not present in $_stock_kmods_dir"
    fi
    run_offline_tracks
    _op_rc=$?
    ( : > "$OFFLINE_DONE" ) 2>/dev/null || true
    return "$_op_rc"
}

if [ "${_NV_RS_VALIDATE_PHASE:-}" = "offline" ]; then
    unset _NV_RS_VALIDATE_PHASE
    _self_pgid=$(get_pgid "$$")
    if [ "$_self_pgid" != "$$" ]; then
        echo "error: offline validation worker failed to enter dedicated process group (pid=$$ pgid=${_self_pgid:-unknown})" >&2
        exit 2
    fi
    trap 'wait 2>/dev/null || true; close_semaphores; exit 143' HUP INT TERM
    run_offline_phase
    exit $?
fi

_is_own_child() {
    _ioc_p=$1
    if [ -r "/proc/$_ioc_p/stat" ]; then
        _ioc_pp=$(awk '{ s=$0; sub(/^.*\) [^ ]+ /, "", s); split(s, a, " "); print a[1] }' "/proc/$_ioc_p/stat" 2>/dev/null || true)
        [ "$_ioc_pp" = "$_RUN_PID" ]
        _ioc_rc=$?
        unset _ioc_p _ioc_pp
        return "$_ioc_rc"
    fi
    if [ -d /proc ]; then
        unset _ioc_p
        return 1
    fi
    unset _ioc_p
    return 0
}

_kill_descendants_fallback() {
    _kd_sig=${2:-TERM}
    _kd_all=""
    _kd_pgrps=""
    _kd_self_pg=$(get_pgid "$_RUN_PID")
    _kd_queue="$1"
    while [ -n "$_kd_queue" ]; do
        _kd_next=""
        for _kd_p in $_kd_queue; do
            [ -n "$_kd_p" ] || continue
            case " $_kd_all " in *" $_kd_p "*) continue ;; esac
            _kd_all="$_kd_p $_kd_all"
            _kd_pg=$(get_pgid "$_kd_p")
            if [ -n "$_kd_pg" ] && [ "$_kd_pg" = "$_kd_p" ] && [ "$_kd_pg" != "$_kd_self_pg" ]; then
                case " $_kd_pgrps " in *" $_kd_pg "*) ;; *) _kd_pgrps="$_kd_pgrps $_kd_pg" ;; esac
            fi
            if command -v ps >/dev/null 2>&1; then
                _kd_kids=$(ps -eo pid=,ppid= 2>/dev/null | awk -v p="$_kd_p" '$2 == p { print $1 }' || true)
                [ -n "$_kd_kids" ] && _kd_next="$_kd_next $_kd_kids"
            fi
        done
        _kd_queue=$_kd_next
    done
    for _kd_pg in $_kd_pgrps; do
        kill -"$_kd_sig" -"$_kd_pg" 2>/dev/null || true
    done
    for _kd_p in $_kd_all; do
        kill -"$_kd_sig" "$_kd_p" 2>/dev/null || true
    done
    unset _kd_sig _kd_all _kd_pgrps _kd_self_pg _kd_queue _kd_next _kd_p _kd_pg _kd_kids
}

_wait_bounded_exit() {
    _wbe_pid=$1
    _wbe_limit=$2
    _wbe_pgrp=${3:-0}
    _wbe_cs=0
    while _pid_alive "$_wbe_pid" || { [ "$_wbe_pgrp" = "1" ] && kill -0 -"$_wbe_pid" 2>/dev/null; }; do
        [ "$_wbe_cs" -ge "$_wbe_limit" ] && break
        if sleep 0.05 2>/dev/null; then
            _wbe_cs=$((_wbe_cs + 5))
        else
            _pid_alive "$_wbe_pid" || { [ "$_wbe_pgrp" = "1" ] && kill -0 -"$_wbe_pid" 2>/dev/null; } || break
            sleep 1
            _wbe_cs=$((_wbe_cs + 100))
        fi
    done
    unset _wbe_pid _wbe_limit _wbe_pgrp _wbe_cs
}

_owned_pgid_alive() {
    _opa_pg=$1
    _opa_sid=$2
    _opa_start=$3
    [ -n "$_opa_pg" ] && [ -n "$_opa_sid" ] && [ -n "$_opa_start" ] || return 1
    if [ -d /proc ]; then
        if command -v find >/dev/null 2>&1 && command -v cat >/dev/null 2>&1; then
            find /proc -maxdepth 2 -mindepth 2 -path '/proc/[0-9]*/stat' -exec cat {} + 2>/dev/null
        else
            for _opa_f in /proc/[0-9]*/stat; do
                [ -r "$_opa_f" ] || continue
                while IFS= read -r _opa_l || [ -n "$_opa_l" ]; do
                    printf '%s\n' "$_opa_l"
                done < "$_opa_f" 2>/dev/null || true
            done
        fi | LC_ALL=C awk -v pg="$_opa_pg" -v sid="$_opa_sid" -v st="$_opa_start" '
            index($0, ")") > 0 {
                pid = match($0, /^[0-9]+ \(/) ? $1 : ""
                sub(/^.*\)[ ]+/, "")
                split($0, a, /[ ]+/)
                if ((st + 0) > 0 && pid == pg && (a[20] + 0) != (st + 0)) {
                    reused = 1
                    exit 1
                }
                if (a[1] != "Z" && a[1] != "X" && a[3] == pg && a[4] == sid && (a[20] + 0) >= (st + 0)) {
                    found = 1
                }
            }
            END { exit((!reused && found) ? 0 : 1) }
        '
        return $?
    fi
    kill -0 -"$_opa_pg" 2>/dev/null
}

_terminate_recorded_worker_pgid() {
    [ -n "${_WORKER_PGID_FILE:-}" ] && [ -r "$_WORKER_PGID_FILE" ] || return 0
    _trw_pgid=""
    _trw_sid=""
    _trw_start=""
    read -r _trw_pgid _trw_sid _trw_start < "$_WORKER_PGID_FILE" 2>/dev/null || true
    case "$_trw_pgid" in ''|*[!0-9]*|0*) _trw_pgid="" ;; esac
    case "$_trw_sid" in ''|*[!0-9]*|0*) _trw_sid="" ;; esac
    case "$_trw_start" in ''|*[!0-9]*) _trw_start="" ;; esac
    _trw_self_pg=$(get_pgid "$_RUN_PID")
    if [ -n "$_trw_pgid" ] && [ -n "$_trw_sid" ] && [ -n "$_trw_start" ] \
        && [ "$_trw_pgid" -gt 1 ] && [ "$_trw_pgid" != "$_RUN_PID" ] && [ "$_trw_pgid" != "$_trw_self_pg" ]; then
        if [ -r /proc/self/stat ]; then
            _trw_self_sid=$(LC_ALL=C awk 'index($0, ")") > 0 { sub(/^.*\)[ ]+/, ""); split($0, a, /[ ]+/); print a[4] }' /proc/self/stat 2>/dev/null || true)
            if [ -n "$_trw_self_sid" ] && [ "$_trw_sid" != "$_trw_self_sid" ]; then
                _trw_pgid=""
            fi
        fi
        if [ -n "$_trw_pgid" ] && _owned_pgid_alive "$_trw_pgid" "$_trw_sid" "$_trw_start"; then
            kill -TERM -"$_trw_pgid" 2>/dev/null || true
            _trw_cs=0
            while _owned_pgid_alive "$_trw_pgid" "$_trw_sid" "$_trw_start"; do
                [ "$_trw_cs" -ge 100 ] && break
                if sleep 0.05 2>/dev/null; then
                    _trw_cs=$((_trw_cs + 5))
                else
                    _owned_pgid_alive "$_trw_pgid" "$_trw_sid" "$_trw_start" || break
                    sleep 1
                    _trw_cs=$((_trw_cs + 100))
                fi
            done
            if _owned_pgid_alive "$_trw_pgid" "$_trw_sid" "$_trw_start"; then
                kill -KILL -"$_trw_pgid" 2>/dev/null || true
                _trw_cs=0
                while _owned_pgid_alive "$_trw_pgid" "$_trw_sid" "$_trw_start"; do
                    [ "$_trw_cs" -ge 100 ] && break
                    if sleep 0.05 2>/dev/null; then
                        _trw_cs=$((_trw_cs + 5))
                    else
                        _owned_pgid_alive "$_trw_pgid" "$_trw_sid" "$_trw_start" || break
                        sleep 1
                        _trw_cs=$((_trw_cs + 100))
                    fi
                done
            fi
        fi
    fi
    unset _trw_pgid _trw_sid _trw_start _trw_self_pg _trw_self_sid _trw_cs
}

cleanup_tracks() {
    trap '' HUP INT TERM
    if [ -n "$_ACTIVE_PID" ]; then
        if _is_own_child "$_ACTIVE_PID"; then
            if [ "$_ACTIVE_IS_SUPERVISOR" = "1" ]; then
                # Signal the Python setpgid supervisor; it forwards TERM to the
                # child process group with bounded KILL escalation. Bound our own
                # wait in case the supervisor itself was stopped or wedged.
                kill -TERM "$_ACTIVE_PID" 2>/dev/null || true
                _wait_bounded_exit "$_ACTIVE_PID" 200 0
                if _pid_alive "$_ACTIVE_PID"; then
                    _kill_descendants_fallback "$_ACTIVE_PID" KILL
                fi
            elif [ "$_ACTIVE_IS_PGRP" = "1" ]; then
                kill -TERM -"$_ACTIVE_PID" 2>/dev/null || kill -TERM "$_ACTIVE_PID" 2>/dev/null || true
                _wait_bounded_exit "$_ACTIVE_PID" 100 1
                if _pid_alive "$_ACTIVE_PID" || kill -0 -"$_ACTIVE_PID" 2>/dev/null; then
                    kill -KILL -"$_ACTIVE_PID" 2>/dev/null || kill -KILL "$_ACTIVE_PID" 2>/dev/null || true
                fi
            else
                _kill_descendants_fallback "$_ACTIVE_PID" TERM
                _wait_bounded_exit "$_ACTIVE_PID" 100 0
                if _pid_alive "$_ACTIVE_PID"; then
                    _kill_descendants_fallback "$_ACTIVE_PID" KILL
                fi
            fi
            wait "$_ACTIVE_PID" 2>/dev/null || true
        fi
        _ACTIVE_PID=""
        _ACTIVE_IS_PGRP=0
        _ACTIVE_IS_SUPERVISOR=0
    fi
    _terminate_recorded_worker_pgid
    rm -f "$LOGS/.host_rlibs.out.$_RUN_PID" "$LOGS/.host_rlibs.err.$_RUN_PID" "$MODULES_OK" "$OFFLINE_DONE" "$_WORKER_PGID_FILE" "$_WORKER_PGID_TMP"
    close_semaphores
}

_on_sig() {
    _sig_code=$1
    if [ "$_LAUNCHING" = "1" ]; then
        _PENDING_SIG=$_sig_code
        return 0
    fi
    trap '' HUP INT TERM
    cleanup_tracks
    exit "$_sig_code"
}
trap '_on_sig 129' HUP
trap '_on_sig 130' INT
trap '_on_sig 143' TERM

# Detect sourced test harnesses that stub sh/python3 as shell functions.
_HAS_STUB_FUNCS=0
case "$(type sh 2>/dev/null || true)" in *function*) _HAS_STUB_FUNCS=1 ;; esac

# Spawn a child in its own dedicated process group via setpgid(0, 0) without
# creating a new session or detaching the controlling TTY (preserving headless
# dash cancellation and TTY-scoped sudo timestamps). Fails closed before exec
# if group creation fails, relays stdout/stderr off the supervision loop via
# poll()-based foreground threads so stty tostop and full caller pipes cannot
# stall supervision or cancellation, and forwards HUP/INT/TERM to the child
# group with bounded SIGKILL escalation.
_PGID_SUPERVISOR='
import fcntl, os, select, signal, socket, stat, sys, threading, time
sigs = [signal.SIGHUP, signal.SIGINT, signal.SIGTERM]
got = []
child_pid = None
child_rc = None
pgrp_confirmed = False
parent_pid = os.getpid()
pgid_file = os.environ.get("_NV_RS_W_PGID_FILE", "")
pgid_tmp = f"{pgid_file}.tmp" if pgid_file else ""
def clear_pgid_file():
    for path in (pgid_file, pgid_tmp):
        if path:
            try:
                os.unlink(path)
            except OSError:
                pass
def close_fds(*fds):
    for fd in fds:
        if fd is not None and fd >= 0:
            try:
                os.close(fd)
            except OSError:
                pass
def write_stderr_best_effort(text):
    try:
        msg = text.encode("utf-8", "replace")[:4096]
        mode = os.fstat(2).st_mode
        if stat.S_ISREG(mode):
            os.write(2, msg)
        elif stat.S_ISSOCK(mode):
            dup_fd = os.dup(2)
            sock = None
            try:
                sock = socket.socket(fileno=dup_fd)
                sock.send(msg, socket.MSG_DONTWAIT)
            finally:
                if sock is not None:
                    sock.close()
                else:
                    os.close(dup_fd)
        else:
            nb_fd = None
            try:
                nb_fd = os.open("/proc/self/fd/2", os.O_WRONLY | os.O_NONBLOCK | os.O_NOCTTY)
            except OSError:
                nb_fd = None
            if nb_fd is not None:
                try:
                    os.write(nb_fd, msg)
                finally:
                    os.close(nb_fd)
            else:
                ep = select.poll()
                ep.register(2, select.POLLOUT)
                ev = ep.poll(0)
                if ev and (ev[0][1] & select.POLLOUT):
                    def on_alrm(_sig, _frame):
                        raise TimeoutError()
                    old_h = signal.signal(signal.SIGALRM, on_alrm)
                    signal.siginterrupt(signal.SIGALRM, True)
                    signal.pthread_sigmask(signal.SIG_UNBLOCK, [signal.SIGALRM])
                    signal.setitimer(signal.ITIMER_REAL, 0.05, 0.02)
                    try:
                        os.write(2, msg)
                    finally:
                        signal.signal(signal.SIGALRM, signal.SIG_IGN)
                        signal.setitimer(signal.ITIMER_REAL, 0, 0)
                        signal.signal(signal.SIGALRM, old_h)
    except (OSError, TimeoutError):
        pass
def on_sig(signum, _frame):
    got.append(signum)
for s in sigs:
    signal.signal(s, on_sig)
_on_linux = sys.platform.startswith("linux")
_prctl = None
_close_range = None
if _on_linux:
    try:
        import ctypes
        _libc = ctypes.CDLL(None)
        _prctl = _libc.prctl
        _prctl.argtypes = [
            ctypes.c_int,
            ctypes.c_ulong,
            ctypes.c_ulong,
            ctypes.c_ulong,
            ctypes.c_ulong,
        ]
        _prctl.restype = ctypes.c_int
        _cr = getattr(_libc, "close_range", None)
        if _cr is not None:
            _cr.argtypes = [ctypes.c_uint, ctypes.c_uint, ctypes.c_uint]
            _cr.restype = ctypes.c_int
            _close_range = _cr
    except (ImportError, AttributeError, OSError):
        _prctl = None
        _close_range = None
outer_pid = int(os.environ.get("_NV_RS_W_RUN_PID", "0") or 0)
logs_dir = os.environ.get("_NV_RS_W_LOGS", "")
offline_markers = [
    os.environ.get("_NV_RS_W_MODULES_OK", ""),
    os.environ.get("_NV_RS_W_OFFLINE_DONE", ""),
]
if logs_dir and outer_pid > 1:
    offline_markers.extend([
        os.path.join(logs_dir, f".host_rlibs.out.{outer_pid}"),
        os.path.join(logs_dir, f".host_rlibs.err.{outer_pid}"),
    ])
sem_dir = os.path.join(logs_dir, f".sem.{outer_pid}") if (logs_dir and outer_pid > 1) else ""
parent_dead = False
def is_parent_dead():
    return parent_dead or (_on_linux and outer_pid > 1 and os.getppid() != outer_pid)
def clear_offline_markers():
    for path in offline_markers:
        if path:
            try:
                os.unlink(path)
            except OSError:
                pass
    if sem_dir:
        for name in ("heavy.fifo", "light.fifo"):
            try:
                os.unlink(os.path.join(sem_dir, name))
            except OSError:
                pass
        try:
            os.rmdir(sem_dir)
        except OSError:
            pass
mask_sigs = list(sigs)
def on_pdeath(_signum, _frame):
    global parent_dead
    parent_dead = True
    got.append(signal.SIGTERM)
if _on_linux and outer_pid > 1:
    mask_sigs.append(signal.SIGUSR1)
    signal.signal(signal.SIGUSR1, on_pdeath)
    signal.pthread_sigmask(signal.SIG_UNBLOCK, [signal.SIGUSR1])
    if _prctl is None or _prctl(1, signal.SIGUSR1, 0, 0, 0) != 0:
        write_stderr_best_effort("error: failed to arm supervisor parent-death signal\n")
        raise SystemExit(2)
    if os.getppid() != outer_pid:
        clear_offline_markers()
        raise SystemExit(143)
def _decode_status(st):
    if os.WIFSIGNALED(st):
        return -os.WTERMSIG(st)
    if os.WIFEXITED(st):
        return os.WEXITSTATUS(st)
    return 1
def poll_child():
    global child_rc
    if child_rc is not None or child_pid is None:
        return child_rc
    while True:
        try:
            pid, st = os.waitpid(child_pid, os.WNOHANG)
            break
        except InterruptedError:
            continue
        except ChildProcessError:
            child_rc = 1
            return child_rc
    if pid == child_pid:
        child_rc = _decode_status(st)
    return child_rc
def wait_child_blocking():
    global child_rc
    if child_rc is not None or child_pid is None:
        return child_rc
    while True:
        try:
            pid, st = os.waitpid(child_pid, 0)
            if pid == child_pid:
                child_rc = _decode_status(st)
                return child_rc
        except InterruptedError:
            continue
        except ChildProcessError:
            child_rc = 1
            return child_rc
def group_alive():
    if child_pid is None:
        return False
    if not pgrp_confirmed:
        return poll_child() is None
    try:
        os.killpg(child_pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
def group_has_live_members():
    if child_pid is None:
        return False
    if poll_child() is None:
        return True
    if not pgrp_confirmed:
        return False
    try:
        os.killpg(child_pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    if not os.access("/proc/self/stat", os.R_OK):
        return True
    try:
        entries = os.listdir("/proc")
    except OSError:
        return True
    target = str(child_pid).encode("ascii")
    for name in entries:
        if not name.isdigit():
            continue
        try:
            with open(f"/proc/{name}/stat", "rb") as fh:
                raw = fh.read(4096)
        except OSError:
            continue
        idx = raw.rfind(b")")
        if idx == -1:
            continue
        fields = raw[idx + 1:].split()
        if len(fields) > 2 and fields[2] == target and fields[0] not in (b"Z", b"X"):
            return True
    return False
def abort_startup_child():
    if child_pid is None:
        return
    if poll_child() is None:
        try:
            if os.getpgid(child_pid) == child_pid:
                os.killpg(child_pid, signal.SIGKILL)
            else:
                os.kill(child_pid, signal.SIGKILL)
        except OSError:
            try:
                os.kill(child_pid, signal.SIGKILL)
            except OSError:
                pass
        wait_child_blocking()
    clear_pgid_file()
    if is_parent_dead():
        clear_offline_markers()
def terminate_worker():
    if child_pid is None:
        return
    if pgrp_confirmed:
        try:
            os.killpg(child_pid, signal.SIGTERM)
        except OSError:
            pass
    elif poll_child() is None:
        try:
            os.kill(child_pid, signal.SIGTERM)
        except OSError:
            pass
    done = False
    deadline = time.monotonic() + 1.0
    while time.monotonic() < deadline:
        poll_child()
        if child_rc is not None and not group_alive():
            done = True
            break
        time.sleep(0.01)
    if not done:
        if pgrp_confirmed:
            try:
                os.killpg(child_pid, signal.SIGKILL)
            except OSError:
                pass
        elif poll_child() is None:
            try:
                os.kill(child_pid, signal.SIGKILL)
            except OSError:
                pass
        wait_child_blocking()
        if pgrp_confirmed:
            kill_deadline = time.monotonic() + 1.0
            while time.monotonic() < kill_deadline and group_alive():
                time.sleep(0.01)
    if not group_alive() or not group_has_live_members():
        clear_pgid_file()
        if is_parent_dead():
            clear_offline_markers()
def read_err_rest(fd):
    buf = bytearray()
    p = select.poll()
    p.register(fd, select.POLLIN | select.POLLHUP | select.POLLERR)
    deadline = time.monotonic() + 1.0
    while len(buf) < 4096 and time.monotonic() < deadline:
        try:
            ev = p.poll(20)
        except InterruptedError:
            continue
        except OSError:
            break
        if not ev:
            continue
        try:
            chunk = os.read(fd, 4096 - len(buf))
        except InterruptedError:
            continue
        except OSError:
            break
        if not chunk:
            break
        buf.extend(chunk)
    return bytes(buf)
out_r = out_w = err_r = err_w = st_r = st_w = go_r = go_w = -1
signal.pthread_sigmask(signal.SIG_BLOCK, mask_sigs)
try:
    if got:
        raise SystemExit(128 + got[-1])
    out_r, out_w = os.pipe()
    err_r, err_w = os.pipe()
    st_r, st_w = os.pipe()
    go_r, go_w = os.pipe()
    child_pid = os.fork()
except BaseException as exc:
    signal.pthread_sigmask(signal.SIG_UNBLOCK, mask_sigs)
    close_fds(out_r, out_w, err_r, err_w, st_r, st_w, go_r, go_w)
    if isinstance(exc, SystemExit):
        raise
    clear_pgid_file()
    write_stderr_best_effort(f"error: failed to enter dedicated process group: {exc}\n")
    raise SystemExit(2)
if child_pid == 0:
    try:
        close_fds(out_r, err_r, st_r, go_w)
        for s in mask_sigs:
            signal.signal(s, signal.SIG_DFL)
        if _on_linux:
            if _prctl is None or _prctl(1, signal.SIGKILL, 0, 0, 0) != 0:
                raise OSError("failed to arm PR_SET_PDEATHSIG")
            if os.getppid() != parent_pid:
                os._exit(129)
        os.setpgid(0, 0)
        if pgid_file:
            pid = os.getpid()
            sid = os.getsid(0)
            start = 0
            try:
                sfd = os.open("/proc/self/stat", os.O_RDONLY)
                try:
                    raw = os.read(sfd, 4096)
                finally:
                    os.close(sfd)
                idx = raw.rfind(b")")
                if idx != -1:
                    fields = raw[idx + 1:].split()
                    if len(fields) > 19 and fields[19].isdigit():
                        start = int(fields[19])
            except OSError:
                pass
            tmp = pgid_tmp
            tfd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            payload = f"{pid} {sid} {start}\n".encode("ascii")
            view = memoryview(payload)
            try:
                while view:
                    n = os.write(tfd, view)
                    if n <= 0:
                        raise OSError("short write to worker pgid record")
                    view = view[n:]
            except BaseException:
                os.close(tfd)
                try:
                    os.unlink(tmp)
                except OSError:
                    pass
                raise
            os.close(tfd)
            try:
                os.replace(tmp, pgid_file)
            except BaseException:
                try:
                    os.unlink(tmp)
                except OSError:
                    pass
                raise
            if os.getppid() != parent_pid:
                try:
                    os.unlink(pgid_file)
                except OSError:
                    pass
                os._exit(129)
        while True:
            try:
                if os.write(st_w, b"R") == 1:
                    break
            except InterruptedError:
                continue
        while True:
            try:
                go = os.read(go_r, 1)
                break
            except InterruptedError:
                continue
        os.close(go_r)
        if go != b"G":
            os._exit(143)
        if _on_linux and os.getppid() != parent_pid:
            os._exit(129)
        if out_w < 3:
            nfd = fcntl.fcntl(out_w, fcntl.F_DUPFD_CLOEXEC, 3)
            os.close(out_w)
            out_w = nfd
        if err_w < 3:
            nfd = fcntl.fcntl(err_w, fcntl.F_DUPFD_CLOEXEC, 3)
            os.close(err_w)
            err_w = nfd
        if st_w < 3:
            nfd = fcntl.fcntl(st_w, fcntl.F_DUPFD_CLOEXEC, 3)
            os.close(st_w)
            st_w = nfd
        os.dup2(out_w, 1)
        os.dup2(err_w, 2)
        os.close(out_w)
        os.close(err_w)
        closed_inherited = False
        for fd_dir in ("/proc/self/fd", "/dev/fd"):
            try:
                fds = [int(name) for name in os.listdir(fd_dir) if name.isdigit()]
                for fd in fds:
                    if fd >= 3 and fd != st_w:
                        try:
                            os.close(fd)
                        except OSError:
                            pass
                closed_inherited = True
                break
            except OSError:
                continue
        if not closed_inherited and _close_range is not None:
            rc1 = _close_range(3, st_w - 1, 0) if st_w > 3 else 0
            rc2 = _close_range(st_w + 1, 0xFFFFFFFF, 0)
            if rc1 == 0 and rc2 == 0:
                closed_inherited = True
        if not closed_inherited:
            max_fd = os.sysconf("SC_OPEN_MAX")
            if max_fd <= 0:
                raise OSError("failed to determine open descriptor limit")
            if st_w > 3:
                os.closerange(3, st_w)
            if st_w + 1 < max_fd:
                os.closerange(st_w + 1, max_fd)
        for sname in ("SIGPIPE", "SIGXFZ", "SIGXFSZ"):
            rsig = getattr(signal, sname, None)
            if rsig is not None:
                signal.signal(rsig, signal.SIG_DFL)
        if _prctl is not None:
            _prctl(1, 0, 0, 0, 0)
        signal.pthread_sigmask(signal.SIG_UNBLOCK, mask_sigs)
        os.execvp(sys.argv[1], sys.argv[1:])
    except BaseException as exc:
        try:
            msg = b"E" + str(exc).encode("utf-8", "replace")[:512]
            mv = memoryview(msg)
            while mv:
                try:
                    n = os.write(st_w, mv)
                    if n <= 0:
                        break
                    mv = mv[n:]
                except InterruptedError:
                    continue
        except OSError:
            pass
        os._exit(127)
close_fds(out_w, err_w, st_w, go_r)
out_w = err_w = st_w = go_r = -1
signal.pthread_sigmask(signal.SIG_UNBLOCK, mask_sigs)
def finish_startup_abort(exit_code=None, diag=None):
    global go_w, st_r
    close_fds(go_w, st_r)
    go_w = st_r = -1
    abort_startup_child()
    close_fds(out_r, err_r)
    if got and exit_code is None:
        os._exit(128 + got[-1])
    if diag is not None:
        write_stderr_best_effort(diag)
    if exit_code is not None:
        os._exit(exit_code)
    raise SystemExit(2)
st_poll = select.poll()
st_poll.register(st_r, select.POLLIN | select.POLLHUP | select.POLLERR)
ready_byte = b""
while True:
    if got:
        finish_startup_abort(exit_code=128 + got[-1])
    try:
        ev = st_poll.poll(20)
    except InterruptedError:
        continue
    except OSError:
        break
    if not ev:
        continue
    try:
        ready_byte = os.read(st_r, 1)
    except InterruptedError:
        continue
    except OSError:
        ready_byte = b""
    break
if ready_byte != b"R":
    err_bytes = read_err_rest(st_r) if ready_byte == b"E" else b""
    err_text = err_bytes.decode("utf-8", "replace") if err_bytes else "child exited during startup"
    finish_startup_abort(diag=f"error: failed to enter dedicated process group: {err_text}\n")
try:
    pgrp_confirmed = (os.getpgid(child_pid) == child_pid)
except OSError:
    pgrp_confirmed = False
grant_abort = None
signal.pthread_sigmask(signal.SIG_BLOCK, mask_sigs)
try:
    if got:
        grant_abort = (128 + got[-1], None)
    elif _on_linux and outer_pid > 1 and os.getppid() != outer_pid:
        parent_dead = True
        grant_abort = (143, None)
    elif not pgrp_confirmed:
        grant_abort = (None, "error: child failed to enter dedicated process group\n")
    else:
        try:
            while True:
                try:
                    if os.write(go_w, b"G") == 1:
                        break
                except InterruptedError:
                    continue
        except OSError:
            pass
        os.close(go_w)
        go_w = -1
finally:
    signal.pthread_sigmask(signal.SIG_UNBLOCK, mask_sigs)
if grant_abort is not None:
    finish_startup_abort(exit_code=grant_abort[0], diag=grant_abort[1])
exec_err = b""
while True:
    if got:
        os.close(st_r)
        st_r = -1
        for s in mask_sigs:
            signal.signal(s, signal.SIG_IGN)
        terminate_worker()
        close_fds(out_r, err_r)
        os._exit(128 + got[-1])
    try:
        ev = st_poll.poll(20)
    except InterruptedError:
        continue
    except OSError:
        break
    if not ev:
        continue
    try:
        chunk = os.read(st_r, 4096)
    except InterruptedError:
        continue
    except OSError:
        break
    if not chunk:
        break
    exec_err = chunk + read_err_rest(st_r)
    break
os.close(st_r)
st_r = -1
if exec_err:
    err_text = (exec_err[1:] if exec_err.startswith(b"E") else exec_err).decode("utf-8", "replace")
    finish_startup_abort(diag=f"error: failed to enter dedicated process group: {err_text}\n")
stop_relay = threading.Event()
relay_error = threading.Event()
threads = []
started_streams = set()
def forward_stream(rfd, dst, rpoll, wpoll):
    try:
        while True:
            if stop_relay.is_set():
                return
            try:
                events = rpoll.poll(20)
            except InterruptedError:
                continue
            except OSError:
                relay_error.set()
                return
            if not events:
                continue
            try:
                chunk = os.read(rfd, 65536)
            except (BlockingIOError, InterruptedError):
                continue
            except OSError:
                relay_error.set()
                return
            if not chunk:
                return
            view = memoryview(chunk)
            while view:
                if stop_relay.is_set():
                    return
                try:
                    wevents = wpoll.poll(20)
                except InterruptedError:
                    continue
                except OSError:
                    relay_error.set()
                    return
                if not wevents:
                    continue
                if wevents[0][1] & (select.POLLERR | select.POLLHUP | select.POLLNVAL):
                    relay_error.set()
                    return
                try:
                    n = os.write(dst, view[:4096])
                except (InterruptedError, BlockingIOError):
                    continue
                except OSError:
                    relay_error.set()
                    return
                if n <= 0:
                    relay_error.set()
                    return
                view = view[n:]
    finally:
        try:
            os.close(rfd)
        except OSError:
            pass
def join_relays(deadline):
    while any(t.is_alive() for t in threads):
        rem = deadline - time.monotonic()
        if rem <= 0:
            break
        for t in threads:
            if t.is_alive():
                t.join(timeout=min(0.02, max(0.0, deadline - time.monotonic())))
def cancel(signum):
    for s in mask_sigs:
        signal.signal(s, signal.SIG_IGN)
    terminate_worker()
    join_relays(time.monotonic() + 0.05)
    stop_relay.set()
    join_relays(time.monotonic() + 0.02)
    for rfd in (out_r, err_r):
        if rfd >= 0 and rfd not in started_streams:
            close_fds(rfd)
    os._exit(128 + signum)
if got:
    cancel(got[-1])
try:
    for rfd, dst in ((out_r, 1), (err_r, 2)):
        if rfd >= 0:
            os.set_blocking(rfd, False)
            rpoll = select.poll()
            rpoll.register(rfd, select.POLLIN | select.POLLHUP | select.POLLERR)
            wpoll = select.poll()
            wpoll.register(dst, select.POLLOUT)
            t = threading.Thread(
                target=forward_stream, args=(rfd, dst, rpoll, wpoll), daemon=True
            )
            t.start()
            started_streams.add(rfd)
            threads.append(t)
except Exception as exc:
    for s in mask_sigs:
        signal.signal(s, signal.SIG_IGN)
    terminate_worker()
    stop_relay.set()
    join_relays(time.monotonic() + 0.05)
    for rfd in (out_r, err_r):
        if rfd >= 0 and rfd not in started_streams:
            close_fds(rfd)
    write_stderr_best_effort(f"error: failed to start output relay: {exc}\n")
    if any(t.is_alive() for t in threads):
        os._exit(2)
    raise SystemExit(2)
delay = 0.0005
while True:
    if got:
        cancel(got[-1])
    rc = poll_child()
    if rc is None:
        time.sleep(delay)
        delay = min(delay * 2.0, 0.02)
        continue
    if got:
        cancel(got[-1])
    if group_alive():
        terminate_worker()
    while any(t.is_alive() for t in threads):
        if got:
            cancel(got[-1])
        for t in threads:
            if t.is_alive():
                t.join(timeout=0.02)
    if got:
        cancel(got[-1])
    if not group_alive() or not group_has_live_members():
        clear_pgid_file()
        if is_parent_dead():
            clear_offline_markers()
    code = rc if rc >= 0 else 128 - rc
    if relay_error.is_set() and code in (0, 1):
        code = 2
    raise SystemExit(code)
'

if [ "$_HAS_STUB_FUNCS" = "0" ]; then
    if ! command -v python3 >/dev/null 2>&1; then
        echo "error: python3 is required to isolate validation jobs in a dedicated process group" >&2
        exit 2
    fi
    if [ -d /proc ] && ! command -v awk >/dev/null 2>&1; then
        echo "error: awk is required to verify process-group cleanup under /proc" >&2
        exit 2
    fi
fi

# Launch the offline tracks inside one dedicated process group (headless-safe
# via python3 setpgid(0, 0) without detaching the TTY) and defer signals until
# _ACTIVE_PID is recorded so cancellation cannot miss the launched job.
_offline_st=0
if [ "$_HAS_STUB_FUNCS" = "0" ] && [ -r "$_SCRIPT_ABS" ]; then
    _PENDING_SIG=""
    _ACTIVE_PID=""
    _ACTIVE_IS_PGRP=0
    _ACTIVE_IS_SUPERVISOR=1
    _LAUNCHING=1
    set +m 2>/dev/null || true
    _NV_RS_VALIDATE_PHASE=offline \
    _NV_RS_W_LOGS="$LOGS" \
    _NV_RS_W_JOBS="$JOBS" \
    _NV_RS_W_HEAVY_JOBS="$HEAVY_JOBS" \
    _NV_RS_W_KBUILD_JOBS="$KBUILD_JOBS" \
    _NV_RS_W_GUEST_PARALLEL="$GUEST_PARALLEL" \
    _NV_RS_W_MODULES_OK="$MODULES_OK" \
    _NV_RS_W_OFFLINE_DONE="$OFFLINE_DONE" \
    _NV_RS_W_PGID_FILE="$_WORKER_PGID_FILE" \
    _NV_RS_W_RUN_PID="$_RUN_PID" \
        python3 -c "$_PGID_SUPERVISOR" /bin/sh "$_SCRIPT_ABS" </dev/null &
    _ACTIVE_PID=$!
    _LAUNCHING=0
    if [ -n "$_PENDING_SIG" ]; then
        cleanup_tracks
        exit "$_PENDING_SIG"
    fi
    wait "$_ACTIVE_PID"
    _offline_st=$?
    _ACTIVE_PID=""
    _ACTIVE_IS_SUPERVISOR=0
else
    _PENDING_SIG=""
    _ACTIVE_PID=""
    _ACTIVE_IS_PGRP=0
    _ACTIVE_IS_SUPERVISOR=0
    _LAUNCHING=1
    set -m 2>/dev/null || true
    (
        trap 'wait 2>/dev/null || true; close_semaphores; exit 143' HUP INT TERM
        run_offline_phase
        exit $?
    ) </dev/null &
    _ACTIVE_PID=$!
    set +m 2>/dev/null || true
    if [ "$(get_pgid "$_ACTIVE_PID")" = "$_ACTIVE_PID" ]; then
        _ACTIVE_IS_PGRP=1
    else
        _ACTIVE_IS_PGRP=0
    fi
    _LAUNCHING=0
    if [ -n "$_PENDING_SIG" ]; then
        cleanup_tracks
        exit "$_PENDING_SIG"
    fi
    wait "$_ACTIVE_PID"
    _offline_st=$?
    _ACTIVE_PID=""
    _ACTIVE_IS_PGRP=0
fi

# Distinguish a completed offline run (exit 0 or 1 with completion marker) from
# supervisor/worker setup failure or abnormal supervisor death: clean up and
# return failure before touching the live host check or summary commands.
if { [ "$_offline_st" -ne 0 ] && [ "$_offline_st" -ne 1 ]; } || [ ! -f "$OFFLINE_DONE" ]; then
    trap - HUP INT TERM
    cleanup_tracks
    if [ "$_offline_st" -ne 0 ]; then
        exit "$_offline_st"
    fi
    exit 1
fi
_terminate_recorded_worker_pgid
rm -f "$_WORKER_PGID_FILE" "$_WORKER_PGID_TMP"
[ "$_offline_st" -ne 0 ] && rc=1

run_pgid_step() {
    _pgs_name=$1
    shift
    _PENDING_SIG=""
    _ACTIVE_PID=""
    _ACTIVE_IS_PGRP=0
    _ACTIVE_IS_SUPERVISOR=0
    rm -f "$_WORKER_PGID_FILE" "$_WORKER_PGID_TMP"
    _LAUNCHING=1
    if [ "$_HAS_STUB_FUNCS" = "0" ]; then
        _ACTIVE_IS_SUPERVISOR=1
        set +m 2>/dev/null || true
        _NV_RS_W_PGID_FILE="$_WORKER_PGID_FILE" \
        _NV_RS_W_RUN_PID="$_RUN_PID" \
            python3 -c "$_PGID_SUPERVISOR" "$@" </dev/null >"$LOGS/$_pgs_name.log" 2>&1 &
        _ACTIVE_PID=$!
    else
        set -m 2>/dev/null || true
        "$@" </dev/null >"$LOGS/$_pgs_name.log" 2>&1 &
        _ACTIVE_PID=$!
        set +m 2>/dev/null || true
        if [ "$(get_pgid "$_ACTIVE_PID")" = "$_ACTIVE_PID" ]; then
            _ACTIVE_IS_PGRP=1
        else
            _ACTIVE_IS_PGRP=0
        fi
    fi
    _LAUNCHING=0
    if [ -n "$_PENDING_SIG" ]; then
        cleanup_tracks
        exit "$_PENDING_SIG"
    fi
    wait "$_ACTIVE_PID"
    _pgs_st=$?
    _ACTIVE_PID=""
    _ACTIVE_IS_PGRP=0
    _ACTIVE_IS_SUPERVISOR=0
    _terminate_recorded_worker_pgid
    rm -f "$_WORKER_PGID_FILE" "$_WORKER_PGID_TMP"
    if [ "$_pgs_st" -eq 0 ]; then
        echo "PASS $_pgs_name"
        return 0
    else
        echo "FAIL $_pgs_name (see $LOGS/$_pgs_name.log)"
        rc=1
        return 1
    fi
}

# A fresh tree needs the compat32 probe before the live control test can run.
if [ "$SKIP_LIVE" = "1" ]; then
    skip_step live "--offline / NV_RS_SKIP_LIVE=1"
elif [ ! -f "$MODULES_OK" ]; then
    skip_step live "modules build failed"
elif [ ! -x target/compat32-rust-driver ] && ! run_pgid_step compat32_build python3 tools/build_compat32_probe.py \
        --node /dev/nvidia-rsctl --out target/compat32-rust-driver; then
    skip_step live "compat32 probe build failed"
else
    # Restore default signal handling before the foreground live step so a runner
    # signal never sends a TERM sweep across run_live_control.py mid-insmod/rmmod.
    trap - HUP INT TERM
    if sudo -n python3 tools/run_live_control.py >"$LOGS/live.log" 2>&1; then
        echo "PASS live"
    else
        echo "FAIL live (see $LOGS/live.log)"
        rc=1
    fi
fi
trap - HUP INT TERM
rm -f "$MODULES_OK" "$OFFLINE_DONE" "$_WORKER_PGID_FILE" "$_WORKER_PGID_TMP"
grep -h "test result" "$LOGS/test.log" | awk '{p+=$4; f+=$6} END{print "tests passed",p,"failed",f}'
MODINFO=$(command -v modinfo 2>/dev/null || ([ -x /sbin/modinfo ] && echo /sbin/modinfo) || ([ -x /usr/sbin/modinfo ] && echo /usr/sbin/modinfo) || true)
if [ -n "$MODINFO" ]; then
    "$MODINFO" -F vermagic kernel-open/nvidia_rs.ko
fi
sha256sum kernel-open/nvidia_rs.ko target/vm-module/nv_rs_edu_test.ko
exit $rc
