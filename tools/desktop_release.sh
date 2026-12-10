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

# A stock module of the installed driver as the kernel's module index resolves it (`modinfo -n`, inside the
# root-owned module tree); tools/check_modeset_symbol_conformance.py defaults to the same files.
nv_rs_stock_ko() { # nv_rs_stock_ko KVER MODULE
    modinfo -k "$1" -n "$2" 2>/dev/null
}

# Sets NV_RS_RELEASE and NV_RS_FORM (580 or 615). The release is NV_RS_DRIVER_VERSION when set, else the version
# of the installed stock nvidia-modeset.ko (the module Stage 1 loads), else NV_RS_RELEASE_DEFAULT.
nv_rs_desktop_release() { # nv_rs_desktop_release KVER
    local ko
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
# The list is read from the very file Stage 1 loads (an absolute path in the root-owned module tree: 615's as
# modinfo resolved it at install, 580's canonical one), so a later change of the module index cannot pair the loaded
# file with another build's dependencies.
# nv_rs_stock_deps prints the list, one per line, and fails when the file cannot be read; a module without
# dependencies prints nothing and succeeds. Install and reload check both stock modules with it before any
# change, and nv_rs_load_stock_deps fails on a lookup or modprobe failure, so a reload stops before its teardown.
nv_rs_stock_deps() { # nv_rs_stock_deps PATH (the stock nvidia-modeset.ko or nvidia-drm.ko Stage 1 loads)
    local deps dep
    case "$1" in
        /*) ;;
        *) echo "error: nv_rs_stock_deps needs the module's absolute path, not '$1'" >&2; return 1 ;;
    esac
    if [ ! -f "$1" ] || ! deps="$(modinfo -F depends "$1" 2>/dev/null)"; then
        echo "error: $1 cannot be read: its dependencies are read from there" >&2
        return 1
    fi
    for dep in ${deps//,/ }; do
        case "${dep//-/_}" in
            nvidia | nvidia_modeset | nvidia_drm | nvidia_uvm) ;;
            *) printf '%s\n' "${dep}" ;;
        esac
    done
}
nv_rs_load_stock_deps() { # nv_rs_load_stock_deps PATH (as nv_rs_stock_deps)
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

# install_desktop_boot.sh, uninstall_desktop_boot.sh and reload_stage1.sh share the boot hook, the menu and the
# installed nvidia_rs modules: one runs at a time (an exclusive lock held until the script exits), so none removes
# or replaces what another has just published.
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

# Prints the kernel release the installed boot hook was written for (its INSTALL_KVER=), nothing without one.
nv_rs_hook_kernel() {
    [ -f "${NV_RS_BOOT_HOOK}" ] || return 0
    sed -n 's/^INSTALL_KVER=\(.*\)$/\1/p' "${NV_RS_BOOT_HOOK}" | head -n 1
}

# 0 when an installed boot hook loads another form than FORM, or for 615 another release than RELEASE: it would
# refuse a bridge of FORM/RELEASE. Sets HOOK_FORM and HOOK_VER (empty without a hook).
nv_rs_hook_differs() { # nv_rs_hook_differs FORM RELEASE
    read -r HOOK_FORM HOOK_VER <<< "$(nv_rs_hook_release)"
    [ -n "${HOOK_FORM}" ] || return 1
    [ "${HOOK_FORM}" != "$1" ] || { [ "$1" = 615 ] && [ "${HOOK_VER}" != "$2" ]; }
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

# Prints the running kernel's lockdown file (securityfs brackets the active level, e.g. "none [integrity]
# confidentiality"), read from /sys/kernel/security or, when securityfs is not mounted there, from a private securityfs
# mount; prints "absent" when securityfs is readable but has no lockdown file (no lockdown LSM), and nothing when
# securityfs cannot be read at all.
nv_rs_lockdown_state() {
    local mnt
    if [ -r /sys/kernel/security/lockdown ]; then
        cat /sys/kernel/security/lockdown
        return 0
    fi
    if [ -d /sys/kernel/security ] && grep -qs ' /sys/kernel/security securityfs ' /proc/mounts; then
        echo absent
        return 0
    fi
    mnt="$(mktemp -d /run/nvidia-rs-securityfs.XXXXXX 2>/dev/null)" || return 0
    if mount -t securityfs securityfs "${mnt}" 2>/dev/null; then
        if [ -r "${mnt}/lockdown" ]; then cat "${mnt}/lockdown"; else echo absent; fi
        umount "${mnt}" 2>/dev/null || true
    fi
    rmdir "${mnt}" 2>/dev/null || true
}

# 0 when the running kernel loads only signed modules, or when that cannot be established: module.sig_enforce, an
# active lockdown at integrity or above (module_sig_check: LOCKDOWN_MODULE_SIGNATURE), a lockdown state that cannot be
# read (securityfs neither mounted nor mountable), or Secure Boot.
nv_rs_signature_required() {
    local sb
    if [ "$(cat /sys/module/module/parameters/sig_enforce 2>/dev/null)" = Y ]; then
        return 0
    fi
    case "$(nv_rs_lockdown_state)" in
        *"[none]"* | absent) ;;
        *) return 0 ;;
    esac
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

# Signing is required. NV_RS_ALLOW_UNSIGNED=1 is the operator's explicit statement that the modules may stay
# unsigned: it is honored only on a running kernel that loads unsigned modules (nv_rs_signature_required), and it also
# covers every boot entry that loads these modules, which then must not enforce signatures either. Prints why and
# fails when unsigned modules are not allowed. Whether a future boot enforces signatures is not guessed from GRUB
# configuration.
nv_rs_unsigned_allowed() {
    [ "${NV_RS_ALLOW_UNSIGNED:-0}" = 1 ] || return 1
    if nv_rs_signature_required; then
        echo "error: NV_RS_ALLOW_UNSIGNED=1, but the running kernel loads only signed modules" \
            "(module.sig_enforce, lockdown or Secure Boot)" >&2
        return 1
    fi
}

# Selects how the GRUB menu is regenerated, before anything is changed: update-grub where the distribution has it
# (Debian/Ubuntu; Void ships one too), else grub-mkconfig (or grub2-mkconfig) writing the configuration file GRUB
# reads. Sets NV_RS_GRUB_CFG and NV_RS_GRUB_MKCONFIG (empty for update-grub); fails when there is neither.
nv_rs_grub_select() {
    local mk cfg
    NV_RS_GRUB_MKCONFIG=""
    if command -v update-grub >/dev/null 2>&1; then
        NV_RS_GRUB_CFG=/boot/grub/grub.cfg
        return 0
    fi
    for mk in grub-mkconfig grub2-mkconfig; do
        command -v "${mk}" >/dev/null 2>&1 || continue
        for cfg in /boot/grub/grub.cfg /boot/grub2/grub.cfg; do
            if [ -f "${cfg}" ]; then
                NV_RS_GRUB_MKCONFIG="${mk}"
                NV_RS_GRUB_CFG="${cfg}"
                return 0
            fi
        done
    done
    echo "error: no update-grub, and no grub-mkconfig/grub2-mkconfig with /boot/grub/grub.cfg or /boot/grub2/grub.cfg" >&2
    return 1
}

# Regenerates the GRUB menu the way nv_rs_grub_select chose.
nv_rs_grub_update() {
    if [ -z "${NV_RS_GRUB_MKCONFIG}" ]; then
        update-grub
    else
        "${NV_RS_GRUB_MKCONFIG}" -o "${NV_RS_GRUB_CFG}"
    fi
}

# Signs the modules with tools/sign_modules.sh. A missing signing key is an error unless nv_rs_unsigned_allowed.
nv_rs_sign_modules() { # nv_rs_sign_modules REPO_ROOT KO...
    local root="$1" optional=0
    shift
    if nv_rs_unsigned_allowed 2>/dev/null; then
        optional=1
    fi
    NV_RS_SIGN_OPTIONAL="${optional}" bash "${root}/tools/sign_modules.sh" "$@"
}
