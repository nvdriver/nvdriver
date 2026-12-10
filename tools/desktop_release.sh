# shellcheck shell=bash
# Sourced (bash) by tools/install_desktop_boot.sh and tools/reload_stage1.sh: the release of the installed stock
# driver the Stage 1 desktop runs against (nvidia_rs + nvidia_rs_modeset_bridge + the stock nvidia-modeset.ko and
# nvidia-drm.ko), and what follows from it. install_desktop_boot.sh copies the functions its boot hook needs into
# the hook with `declare -f`, so the hook runs the same code without the repository.
#
# Supported releases; any other is refused:
# - 580.x: nvidia_rs presents the 580 RM API (gsp_abi=580 driver_version=<release>); the stock modules come from
#   Ubuntu's kernel/nvidia-580-open (unchanged). Stage 2 (own nvidia_rs_modeset.ko, 580's nvkms-api.h) too.
# - 615.71.09: nvidia_rs boots GSP-RM 615 through its driver profile (ga10x_gsp_rm=<release>, as
#   `GSP_RM=615 tools/ada_single_gpu_trial.sh run`); the bridge must be built for it
#   (`make modeset-bridge NV_RS_MODESET_RELEASE=615.71.09`, MODULE_VERSION = the release); the stock modules are
#   where modinfo finds them. Stage 1 only: Stage 2's nvkms-api.h is 580's.

# The exact release, not the major: `ga10x_gsp_rm=615` would pick the newest compiled-in 615 profile, and the
# firmware nvidia_rs loads is nvidia/<release>/ (as in tools/ada_single_gpu_trial.sh).
NV_RS_RELEASE_615=615.71.09
# Used when no stock nvidia-modeset.ko is installed, as the 580 scripts always did (Stage 2 needs none).
NV_RS_RELEASE_DEFAULT=580.178.04

# A 580 stock module at its canonical path, in whatever compression form is installed (the canonical .ko path when
# none is, so diagnostics name it).
nv_rs_stock_580_ko() { # nv_rs_stock_580_ko KVER MODULE
    local base="/lib/modules/$1/kernel/nvidia-580-open/$2.ko" path
    for path in "$base"{,.zst,.xz,.gz}; do
        if [ -f "$path" ]; then
            printf '%s\n' "$path"
            return
        fi
    done
    printf '%s\n' "$base"
}

# True when PATH and every directory above it are owned by root and writable by no one else (a group- or
# world-writable directory, sticky or not, fails).
nv_rs_root_only_writable() { # nv_rs_root_only_writable PATH
    local p="$1" uid mode
    while :; do
        read -r uid mode <<< "$(stat -c '%u %a' -- "$p" 2>/dev/null)" || return 1
        if [ "${uid:-x}" != 0 ] || [ $((8#${mode:-777} & 8#022)) -ne 0 ]; then
            return 1
        fi
        [ "$p" = / ] && return 0
        p="$(dirname -- "$p")"
    done
}

# A stock module of the installed driver: NV_RS_STOCK_MODESET_KO / NV_RS_STOCK_DRM_KO, else `modinfo -n`. This is
# the rule of tools/check_modeset_symbol_conformance.py, which checks the bridge against the same files.
nv_rs_stock_ko() { # nv_rs_stock_ko KVER MODULE
    local override=""
    case "$2" in
        nvidia-modeset) override="${NV_RS_STOCK_MODESET_KO:-}" ;;
        nvidia-drm) override="${NV_RS_STOCK_DRM_KO:-}" ;;
    esac
    if [ -n "${override}" ]; then
        printf '%s\n' "${override}"
    else
        modinfo -k "$1" -n "$2" 2>/dev/null
    fi
}

# Root-owned snapshot of a stock-module override that is loaded by path, so a file another account can change never
# reaches insmod. SRC is copied into DIR under a temporary name, the release is checked on the copy, and only then
# is the copy moved to DIR/NAME.ko<compression suffix of SRC>. Other snapshots in DIR stay: a caller that publishes
# a boot hook naming them removes the ones it no longer names only after the new hook is in place. DIR must be
# outside /lib/modules: depmod would index a NAME.ko there and prefer it to the stock module.
# Prints the snapshot's path.
nv_rs_snapshot_ko() { # nv_rs_snapshot_ko SRC DIR NAME RELEASE
    local src="$1" dir="$2" name="$3" ext dst tmp
    ext="${src##*.ko}"
    dst="${dir}/${name}.ko${ext}"
    install -d -m 0755 -o root -g root "${dir}" || return 1
    tmp="$(mktemp --suffix=".ko${ext}" "${dir}/.${name}.XXXXXX")" || return 1
    if ! install -m 0644 -o root -g root "${src}" "${tmp}" || ! nv_rs_check_release "${tmp}" "$4"; then
        rm -f -- "${tmp}"
        return 1
    fi
    mv -f -- "${tmp}" "${dst}" || return 1
    printf '%s\n' "${dst}"
}

# Sets NV_RS_RELEASE and NV_RS_FORM (580 or 615). The release is NV_RS_DRIVER_VERSION when set, else the version
# of the installed stock nvidia-modeset.ko (the module Stage 1 loads), else NV_RS_RELEASE_DEFAULT.
# A stock-module override must be an absolute path (the boot hook loads its snapshot as root at boot, with no
# working directory of the caller) to a file only root can change: the file it resolves to and every directory above
# it, and every directory above the path as given, are owned by root and writable by no one else. The release check
# does not authenticate the bytes, and with signature enforcement off they would reach the kernel.
nv_rs_desktop_release() { # nv_rs_desktop_release KVER
    local ko var
    for var in NV_RS_STOCK_MODESET_KO NV_RS_STOCK_DRM_KO; do
        [ -n "${!var:-}" ] || continue
        case "${!var}" in
            /*) ;;
            *)
                echo "error: ${var} must be an absolute path (${!var})" >&2
                return 1
                ;;
        esac
        if ! nv_rs_root_only_writable "$(dirname -- "${!var}")" \
            || ! nv_rs_root_only_writable "$(readlink -f -- "${!var}")"; then
            echo "error: ${var} (${!var}) must be a root-owned file in root-owned directories that only root can" \
                "write" >&2
            return 1
        fi
    done
    NV_RS_RELEASE="${NV_RS_DRIVER_VERSION:-}"
    if [ -z "${NV_RS_RELEASE}" ]; then
        ko="$(nv_rs_stock_ko "$1" nvidia-modeset)" || ko=""
        if [ -n "${ko}" ]; then
            NV_RS_RELEASE="$(modinfo -F version "${ko}" 2>/dev/null)" || NV_RS_RELEASE=""
        fi
        if [ -z "${NV_RS_RELEASE}" ]; then
            echo "note: no stock nvidia-modeset.ko found for ${1}; assuming ${NV_RS_RELEASE_DEFAULT}" >&2
            NV_RS_RELEASE="${NV_RS_RELEASE_DEFAULT}"
        fi
    fi
    # shellcheck disable=SC2034 # NV_RS_FORM is read by the scripts that source this file
    case "${NV_RS_RELEASE}" in
        580.*) NV_RS_FORM=580 ;;
        "${NV_RS_RELEASE_615}") NV_RS_FORM=615 ;;
        *)
            echo "error: driver release '${NV_RS_RELEASE}' is not supported by the nvidia_rs desktop" \
                "(580.x or ${NV_RS_RELEASE_615}); for the 580 Stage 2 stack alone set NV_RS_DRIVER_VERSION=580.178.04" >&2
            return 1
            ;;
    esac
}

# The nvidia_rs parameters that select the release, on top of compat_chardev_major, pci_target and
# runtime_engines. 615: as the 615 trial (tools/ada_single_gpu_trial.sh INSMOD_ARGS, GSP_RM=615), which keeps
# gsp_abi=580.
nv_rs_release_args() { # nv_rs_release_args FORM DRIVER_VERSION
    case "$1" in
        580) printf '%s\n' "gsp_abi=580 driver_version=$2" ;;
        615) printf '%s\n' "gsp_abi=580 ga10x_gsp_rm=$2 driver_version=$2" ;;
        *) echo "error: unknown desktop release form '$1'" >&2; return 1 ;;
    esac
}

# 0 when the module's `version:` is RELEASE. Stock nvidia-modeset.ko hands the RM its NV_VERSION_STRING and the
# RM refuses a different one (615 nv-modeset-interface.c:162; the bridge follows it), and nvidia-drm.ko is
# refused by an nvidia-modeset.ko of another version (615 nvkms-kapi.c:4139). Both carry
# MODULE_VERSION(NV_VERSION_STRING) (615 nvidia-modeset-linux.c:2299, nvidia-drm-linux.c:78).
nv_rs_check_release() { # nv_rs_check_release KO RELEASE
    local v
    v="$(modinfo -F version "$1" 2>/dev/null)" || v=""
    if [ "${v}" = "$2" ]; then
        return 0
    fi
    echo "error: $1 is version '${v:-<none>}', not $2" >&2
    return 1
}

# Loads what a stock module depends on (its modinfo `depends:`) except the NVIDIA modules that nvidia_rs and the
# bridge stand in for: `insmod <path>` resolves no dependencies. Without the stock nvidia.ko nothing else pulls in
# helpers such as drm_display_helper or drm_client_lib (on the user's Void 7.3 kernel nvidia_drm uses both, and
# `insmod nvidia-drm.ko` failed with "Unknown symbol in module" while only drm_ttm_helper and video were loaded).
# 615 reads the list from the module NAME as the running kernel's module index resolves it (root-owned
# /lib/modules), never from an override file: an override's bytes only ever reach insmod and the kernel's checks,
# and one that needs a module the indexed stock module does not is refused there ("Unknown symbol"). 580 loads its
# stock modules from their canonical paths in the module tree and reads the list from those files (an absolute
# path), so it does not depend on the index.
# nv_rs_stock_deps prints the list, one per line, and fails when NAME is not in the module index or the file cannot
# be read; a module without dependencies prints nothing and succeeds. Install and reload check both stock modules with it before any
# change, and nv_rs_load_stock_deps fails on a lookup or modprobe failure, so a reload stops before its teardown.
nv_rs_stock_deps() { # nv_rs_stock_deps NAME|PATH (nvidia-modeset or nvidia-drm; a 580 canonical path)
    local deps dep
    case "$1" in
        /*)
            if [ ! -f "$1" ] || ! deps="$(modinfo -F depends "$1" 2>/dev/null)"; then
                echo "error: $1 cannot be read: its dependencies are read from there" >&2
                return 1
            fi
            ;;
        *)
            if ! modinfo -n "$1" >/dev/null 2>&1 || ! deps="$(modinfo -F depends "$1" 2>/dev/null)"; then
                echo "error: $1 is not in the module index of $(uname -r): its dependencies are read from there" >&2
                return 1
            fi
            ;;
    esac
    for dep in ${deps//,/ }; do
        case "${dep//-/_}" in
            nvidia | nvidia_modeset | nvidia_drm | nvidia_uvm) ;;
            *) printf '%s\n' "${dep}" ;;
        esac
    done
}
nv_rs_load_stock_deps() { # nv_rs_load_stock_deps NAME|PATH (as nv_rs_stock_deps)
    local deps dep
    deps="$(nv_rs_stock_deps "$1")" || return 1
    for dep in ${deps}; do
        if ! modprobe "${dep}"; then
            echo "error: modprobe ${dep} (a dependency of $1) failed" >&2
            return 1
        fi
    done
}

fw_file_exists() { # fw_file_exists KVER RELATIVE_PATH (the request_firmware search path)
    local dir
    for dir in "/lib/firmware/updates/$1" "/lib/firmware/updates" "/lib/firmware/$1" "/lib/firmware"; do
        if [ -r "${dir}/$2" ] || [ -r "${dir}/$2.zst" ] || [ -r "${dir}/$2.xz" ]; then
            return 0
        fi
    done
    return 1
}

# Prints the firmware files of the release that are missing (empty for 580: its files are checked per chip by
# the callers). 615: GSP-RM and its ucodes, both required on AD10x (src/nvidia/kernel/ga10x_gsp.rs,
# RmFetchGspRmImages), installed by the 615 driver itself.
nv_rs_release_fw_missing() { # nv_rs_release_fw_missing KVER FORM RELEASE
    local fw
    [ "$2" = 615 ] || return 0
    for fw in gsp_ga10x.bin ucodes_ga10x.bin; do
        fw_file_exists "$1" "nvidia/$3/${fw}" || printf ' %s' "nvidia/$3/${fw}"
    done
}

# --- The machine around the desktop: init system, display manager, module signatures ---
# Ubuntu runs systemd and GDM with Secure Boot and a MOK; Void Linux runs runit and its display manager as a runit
# service. The scripts differ only in how the boot hook is started, how the display manager is stopped and
# started, and whether the modules must be signed.

# Under runit the boot hook is started from a core service of its own: runit stage 1 (/etc/runit/1) sources every
# /etc/runit/core-services/*.sh once udev and the file systems are up, and stage 2 starts the display manager after
# that. /etc/rc.local stays as the administrator left it.
# shellcheck disable=SC2034 # read by the scripts that source this file
NV_RS_RUNIT_HOOK=/etc/runit/core-services/99-nvidia-rs-boot.sh

# install_desktop_boot.sh and uninstall_desktop_boot.sh share the boot hook, the menu and the stock-module snapshot
# directory: one runs at a time (an exclusive lock held until the script exits), so neither removes what the other
# has just published.
nv_rs_desktop_lock() {
    exec 9> /run/nvidia-rs-desktop.lock || return 1
    if ! flock -n 9; then
        echo "error: another install_desktop_boot.sh / uninstall_desktop_boot.sh / reload_stage1.sh is running" >&2
        return 1
    fi
}

NV_RS_BOOT_HOOK=/usr/local/sbin/nvidia-rs-boot.sh
# Prints the form the installed boot hook loads and, for 615, its release ("580 " or "615 615.71.09"); nothing
# without a hook. Read from the hook's own assignments, which install_desktop_boot.sh writes with printf %q (FORM=
# and, for 615, DRIVER_VER=); the hook is never executed. A hook without FORM= was written by the 580-only scripts.
nv_rs_hook_release() {
    local form ver=""
    [ -f "${NV_RS_BOOT_HOOK}" ] || return 0
    form="$(sed -n 's/^FORM=\([0-9][0-9]*\)$/\1/p' "${NV_RS_BOOT_HOOK}" | head -n 1)"
    form="${form:-580}"
    if [ "${form}" = 615 ]; then
        ver="$(sed -n 's/^DRIVER_VER=\([0-9][0-9.]*\)$/\1/p' "${NV_RS_BOOT_HOOK}" | head -n 1)"
    fi
    printf '%s %s\n' "${form}" "${ver}"
}

nv_rs_init_system() { # prints systemd or runit
    if [ -d /run/systemd/system ]; then
        echo systemd
    elif [ -d /run/runit ] || [ "$(readlink /sbin/init 2>/dev/null)" = runit-init ]; then
        echo runit
    else
        echo "error: neither systemd nor runit runs this machine" >&2
        return 1
    fi
}

# The display manager service: gdm3 under systemd; under runit the first enabled one in /var/service.
nv_rs_dm_service() { # nv_rs_dm_service INIT
    local dm
    case "$1" in
        systemd) echo gdm3 ;;
        runit)
            for dm in sddm gdm lightdm lxdm greetd ly; do
                if [ -e "/var/service/${dm}" ]; then
                    echo "${dm}"
                    return 0
                fi
            done
            echo "error: no display manager service enabled in /var/service" >&2
            return 1
            ;;
        *) echo "error: unknown init system '$1'" >&2; return 1 ;;
    esac
}

nv_rs_dm() { # nv_rs_dm INIT is-active|stop|start SERVICE
    case "$1:$2" in
        systemd:is-active) systemctl is-active --quiet "$3" ;;
        systemd:stop | systemd:start) systemctl "$2" "$3" ;;
        runit:is-active) sv status "$3" 2>/dev/null | grep -q '^run:' ;;
        runit:stop | runit:start) sv "$2" "$3" ;;
        *) echo "error: nv_rs_dm $*" >&2; return 1 ;;
    esac
}

# 0 when the kernel loads only signed modules: Secure Boot (lockdown) or module.sig_enforce. Otherwise an unsigned
# module loads and taints the kernel (E), and tools/sign_modules.sh may skip a machine without a signing key.
nv_rs_signature_required() {
    local sb
    if [ "$(cat /sys/module/module/parameters/sig_enforce 2>/dev/null)" = Y ]; then
        return 0
    fi
    # mokutil's answer when it gives one; when it fails (no EFI variable access, no shim), the EFI variable itself
    if command -v mokutil >/dev/null 2>&1 && sb="$(mokutil --sb-state 2>/dev/null)"; then
        case "${sb}" in
            *'SecureBoot enabled'*) return 0 ;;
            *) return 1 ;;
        esac
    fi
    sb="$(od -An -tu1 -j4 -N1 /sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c \
        2>/dev/null | tr -d ' ')"
    [ "${sb}" = 1 ]
}

# Signs the modules with tools/sign_modules.sh; a missing signing key is an error only when signatures are required.
nv_rs_sign_modules() { # nv_rs_sign_modules REPO_ROOT KO...
    local root="$1" optional=1
    shift
    if nv_rs_signature_required; then
        optional=0
    fi
    NV_RS_SIGN_OPTIONAL="${optional}" bash "${root}/tools/sign_modules.sh" "$@"
}
