#!/usr/bin/env bash
# Safely reload Stage 1 live desktop stack:
#   nvidia_rs.ko + nvidia_rs_modeset_bridge.ko + stock nvidia-modeset.ko + stock nvidia-drm.ko
# for the installed driver release (tools/desktop_release.sh: 580.x or 615.71.09; NV_RS_DRIVER_VERSION
# overrides). For 615.71.09 build the bridge with `make modeset-bridge NV_RS_MODESET_RELEASE=615.71.09`.
# Run from an SSH session (stopping the display manager ends any active graphical session): gdm3 under systemd,
# the enabled display manager service under runit (tools/desktop_release.sh, nv_rs_dm_service).
# The replacements must be signed with a MOK key (MOK_KEY/MOK_CERT or the usual locations, tools/sign_modules.sh).
# On a machine without Secure Boot, module.sig_enforce or lockdown, NV_RS_ALLOW_UNSIGNED=1 accepts unsigned modules;
# every boot entry that loads them must then not enforce signatures either.
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "error: run with sudo: sudo bash $0" >&2
    exit 1
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KVER="$(uname -r)"
MOD_DIR="/lib/modules/${KVER}/updates/nvidia-rs"
PCI_BDF="${NV_RS_PCI_TARGET:-0000:01:00.0}"
# shellcheck source=tools/desktop_release.sh
. "${REPO_ROOT}/tools/desktop_release.sh"
nv_rs_desktop_lock || exit 1
nv_rs_desktop_release "${KVER}"
if [ "${NV_RS_FORM}" = 580 ]; then
    STOCK_MODESET="$(nv_rs_stock_580_ko "${KVER}" nvidia-modeset)"
    STOCK_DRM="$(nv_rs_stock_580_ko "${KVER}" nvidia-drm)"
    DRIVER_VER="${NV_RS_DRIVER_VERSION:-$(modinfo -F version "${STOCK_MODESET}" 2>/dev/null || echo 580.178.04)}"
    # the dependencies are read from the canonical files this reload loads
    DEPS_MODESET="${STOCK_MODESET}"
    DEPS_DRM="${STOCK_DRM}"
else
    # Loaded by path (insmod; modprobe would pull in the stock nvidia.ko through `depends: video,nvidia`).
    # Refuse before any teardown unless both are this release.
    DRIVER_VER="${NV_RS_RELEASE}"
    STOCK_MODESET="$(nv_rs_stock_ko "${KVER}" nvidia-modeset)" || STOCK_MODESET=""
    STOCK_DRM="$(nv_rs_stock_ko "${KVER}" nvidia-drm)" || STOCK_DRM=""
    # the dependencies are read from the files this reload loads
    DEPS_MODESET="${STOCK_MODESET}"
    DEPS_DRM="${STOCK_DRM}"
    for ko in "${STOCK_MODESET}" "${STOCK_DRM}"; do
        if [ -z "${ko}" ] || ! nv_rs_check_release "${ko}" "${DRIVER_VER}"; then
            echo "error: stock nvidia-modeset.ko / nvidia-drm.ko of ${DRIVER_VER} not usable (modinfo -n);" \
                "refusing to reload" >&2
            exit 1
        fi
    done
    # The bridge carries its NV_RS_MODESET_RELEASE as MODULE_VERSION and must be this release. Check the one that is
    # about to be loaded (the repository build when present, as it replaces the installed one below) before anything
    # is replaced or torn down.
    BRIDGE_SRC="${REPO_ROOT}/kernel-open/modeset_bridge/nvidia_rs_modeset_bridge.ko"
    if [ ! -f "${BRIDGE_SRC}" ]; then
        BRIDGE_SRC="${MOD_DIR}/nvidia_rs_modeset_bridge.ko"
    fi
    if ! nv_rs_check_release "${BRIDGE_SRC}" "${DRIVER_VER}"; then
        echo "       rebuild the bridge: make modeset-bridge NV_RS_MODESET_RELEASE=${DRIVER_VER}" >&2
        exit 1
    fi
fi
# Work from private copies of the stock modules from here on: the desktop lock keeps the other desktop scripts out,
# not the package manager, and an update that replaces or removes a checked file after this point must not take away
# both the replacement and the files a failed teardown restores from. The copies are checked again and removed on exit.
STOCK_SNAP="$(mktemp -d /run/nvidia-rs-reload.XXXXXX)"
trap 'rm -rf -- "${STOCK_SNAP}"' EXIT
for var in STOCK_MODESET STOCK_DRM; do
    src="${!var}"
    # Stage 1 loads both: a file missing now (or a copy that fails) stops the reload here, before any teardown, so no
    # later step can fall back to the original path.
    if [ -z "${src}" ] || [ ! -f "${src}" ] || ! cp -- "${src}" "${STOCK_SNAP}/$(basename -- "${src}")"; then
        echo "error: cannot copy the stock module ${src:-<${var}>}; nothing was replaced or torn down" >&2
        exit 1
    fi
    printf -v "${var}" '%s' "${STOCK_SNAP}/$(basename -- "${src}")"
done
DEPS_MODESET="${STOCK_MODESET}"
DEPS_DRM="${STOCK_DRM}"
if [ "${NV_RS_FORM}" = 615 ]; then
    for ko in "${STOCK_MODESET}" "${STOCK_DRM}"; do
        nv_rs_check_release "${ko}" "${DRIVER_VER}" || exit 1
    done
fi
# A failed teardown restores the removed modules from the files this reload installs, so the running stack must be
# the same release. Refuse before anything is replaced when it is not (a driver update since the stack was loaded):
# boot the Stage 1 entry instead. A running Stage 2 (nvidia_rs_modeset, 580 only) has no stock nvidia_modeset
# version to compare: it needs a 580 reload and its own modules still installed, which a 615 install withdraws.
if [ -d /sys/module/nvidia_rs_modeset ] || [ -d /sys/module/nvidia_rs_drm ]; then
    if [ "${NV_RS_FORM}" != 580 ] || [ ! -f "${MOD_DIR}/nvidia_rs_modeset.ko" ] || [ ! -f "${MOD_DIR}/nvidia_rs_drm.ko" ]; then
        echo "error: Stage 2 (nvidia_rs_modeset) is running and this reload (${DRIVER_VER}) could not restore it" \
            "after a failed teardown. Boot the Stage 1 entry instead." >&2
        exit 1
    fi
fi
if [ -r /sys/module/nvidia_modeset/version ]; then
    RUNNING_VER="$(cat /sys/module/nvidia_modeset/version)"
    if [ "${RUNNING_VER}" != "${DRIVER_VER}" ]; then
        echo "error: the running nvidia-modeset is ${RUNNING_VER}, this reload loads ${DRIVER_VER}; a failed" \
            "teardown could not restore the running stack. Boot the Stage 1 entry instead." >&2
        exit 1
    fi
fi
# This reload replaces nvidia_rs.ko and the bridge that the installed boot hook loads at the next Stage 1 boot. Refuse
# before anything is replaced when the hook is for another release: the hook would refuse the replaced bridge.
if nv_rs_hook_differs "${NV_RS_FORM}" "${DRIVER_VER}"; then
    echo "error: the installed boot hook (${NV_RS_BOOT_HOOK}) loads form ${HOOK_FORM} ${HOOK_VER}; this reload" \
        "(${DRIVER_VER}) would replace the modules it uses. Run install_desktop_boot.sh for ${DRIVER_VER} first," \
        "or select the hook's release with NV_RS_DRIVER_VERSION." >&2
    exit 1
fi
read -r -a RELEASE_ARGS <<< "$(nv_rs_release_args "${NV_RS_FORM}" "${DRIVER_VER}")"
INIT_SYSTEM="$(nv_rs_init_system)"
DM_SERVICE="$(nv_rs_dm_service "${INIT_SYSTEM}")"

# Pre-flight health check (allow nvidia_rs_rt* normally parked in nv_rs_runtime_park_wait)
STUCK_NV="$(ps -eo pid,stat,comm,wchan:32 | awk '$2 ~ /^D/ && ($3 ~ /nv_open_q|nvidia/) && !($3 ~ /^nvidia_rs_rt/ && $4 == "nv_rs_runtime_park_wait")')"
if [ -n "${STUCK_NV}" ]; then
    echo "error: found uninterruptible (D-state) nvidia process; refusing to reload" >&2
    echo "${STUCK_NV}" >&2
    exit 1
fi

# Ada Lovelace (RTX 40 series) firmware check: cold-boot AD10x requires scrubber-580.bin
# (in ad102/gsp/ or ad102/sec2/) plus bootloader/booter_{load,unload}-580.bin in ad102/gsp/.
if [ -r "/sys/bus/pci/devices/${PCI_BDF}/device" ]; then
    PCI_DEV_HEX="$(cat "/sys/bus/pci/devices/${PCI_BDF}/device" 2>/dev/null || echo 0)"
    PCI_DEV_NUM=$((PCI_DEV_HEX))
    if [ "${PCI_DEV_NUM}" -ge $((0x2680)) ] && [ "${PCI_DEV_NUM}" -le $((0x28ff)) ]; then
        MISSING_ADA_FW=""
        for fw in bootloader-580.bin booter_load-580.bin booter_unload-580.bin; do
            if ! fw_file_exists "${KVER}" "nvidia/ad102/gsp/${fw}"; then
                MISSING_ADA_FW="${MISSING_ADA_FW} ${fw}"
            fi
        done
        if ! fw_file_exists "${KVER}" "nvidia/ad102/gsp/scrubber-580.bin" && \
           ! fw_file_exists "${KVER}" "nvidia/ad102/sec2/scrubber-580.bin"; then
            MISSING_ADA_FW="${MISSING_ADA_FW} scrubber-580.bin"
        fi
        if [ -n "${MISSING_ADA_FW}" ]; then
            RM_OBJ_HINT="/usr/src/nvidia-${DRIVER_VER}/nvidia/nv-kernel.o_binary"
            if [ ! -r "${RM_OBJ_HINT}" ]; then
                RM_OBJ_HINT="$(find /usr/src -maxdepth 3 -path '/usr/src/nvidia-580*/nvidia/nv-kernel.o_binary' 2>/dev/null | head -n 1 || true)"
                [ -n "${RM_OBJ_HINT}" ] || RM_OBJ_HINT="/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary"
            fi
            echo "error: Ada Lovelace GPU (${PCI_BDF}, dev=${PCI_DEV_HEX}) is missing /lib/firmware/nvidia/ad102/gsp/:${MISSING_ADA_FW}" >&2
            echo "       Extract 580 Ada GSP boot/scrubber ucode before cutting over the live desktop:" >&2
            echo "         sudo python3 ${REPO_ROOT}/tools/extract_gsp_boot_ucode.py --rm-object \"${RM_OBJ_HINT}\" --chip ad102 --out-dir /lib/firmware/nvidia" >&2
            if [ "${NV_RS_ALLOW_MISSING_FW:-0}" != "1" ]; then
                echo "       Refusing to stop GDM/unbind stock nvidia without required cold-boot firmware (set NV_RS_ALLOW_MISSING_FW=1 to override)." >&2
                exit 1
            fi
        fi
    elif { [ "${PCI_DEV_NUM}" -ge $((0x2b80)) ] && [ "${PCI_DEV_NUM}" -le $((0x2dff)) ]; } || \
         { [ "${PCI_DEV_NUM}" -ge $((0x2f00)) ] && [ "${PCI_DEV_NUM}" -le $((0x2fff)) ]; }; then
        MISSING_BW_FW=""
        for fw in bootloader-580.bin fmc-580.bin; do
            if ! fw_file_exists "${KVER}" "nvidia/gb202/gsp/${fw}"; then
                MISSING_BW_FW="${MISSING_BW_FW} ${fw}"
            fi
        done
        if [ -n "${MISSING_BW_FW}" ]; then
            RM_OBJ_HINT="/usr/src/nvidia-${DRIVER_VER}/nvidia/nv-kernel.o_binary"
            if [ ! -r "${RM_OBJ_HINT}" ]; then
                RM_OBJ_HINT="$(find /usr/src -maxdepth 3 -path '/usr/src/nvidia-580*/nvidia/nv-kernel.o_binary' 2>/dev/null | head -n 1 || true)"
                [ -n "${RM_OBJ_HINT}" ] || RM_OBJ_HINT="/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary"
            fi
            echo "error: Blackwell GPU (${PCI_BDF}, dev=${PCI_DEV_HEX}) is missing /lib/firmware/nvidia/gb202/gsp/:${MISSING_BW_FW}" >&2
            echo "       Extract 580 Blackwell GSP-FMC ucode before cutting over the live desktop:" >&2
            echo "         sudo python3 ${REPO_ROOT}/tools/extract_gsp_boot_ucode.py --rm-object \"${RM_OBJ_HINT}\" --chip gb202 --out-dir /lib/firmware/nvidia" >&2
            if [ "${NV_RS_ALLOW_MISSING_FW:-0}" != "1" ]; then
                echo "       Refusing to stop GDM/unbind stock nvidia without required cold-boot firmware (set NV_RS_ALLOW_MISSING_FW=1 to override)." >&2
                exit 1
            fi
        fi
    fi
fi
MISSING_RELEASE_FW="$(nv_rs_release_fw_missing "${KVER}" "${NV_RS_FORM}" "${DRIVER_VER}")"
if [ -n "${MISSING_RELEASE_FW}" ]; then
    echo "error: GSP-RM ${DRIVER_VER} firmware missing under /lib/firmware:${MISSING_RELEASE_FW} (installed by the ${DRIVER_VER} driver itself)" >&2
    if [ "${NV_RS_ALLOW_MISSING_FW:-0}" != "1" ]; then
        echo "       Refusing to stop GDM without it (set NV_RS_ALLOW_MISSING_FW=1 to override)." >&2
        exit 1
    fi
fi

# Resolve the selected MOK certificate using the same key-pair precedence as
# tools/sign_modules.sh, with certificate-only fallback for pre-signed modules.
SELECTED_MOK_CERT=""
if [ -n "${MOK_KEY:-}" ] && [ -n "${MOK_CERT:-}" ]; then
    SELECTED_MOK_CERT="${MOK_CERT}"
elif [ -n "${MOK_CERT:-}" ]; then
    SELECTED_MOK_CERT="${MOK_CERT}"
elif [ -r /var/lib/shim-signed/mok/MOK.priv ] && [ -r /var/lib/shim-signed/mok/MOK.der ]; then
    SELECTED_MOK_CERT="/var/lib/shim-signed/mok/MOK.der"
elif [ -r /var/lib/dkms/mok.key ] && [ -r /var/lib/dkms/mok.pub ]; then
    SELECTED_MOK_CERT="/var/lib/dkms/mok.pub"
elif [ -r /var/lib/shim-signed/mok/MOK.der ]; then
    SELECTED_MOK_CERT="/var/lib/shim-signed/mok/MOK.der"
elif [ -r /var/lib/dkms/mok.pub ]; then
    SELECTED_MOK_CERT="/var/lib/dkms/mok.pub"
fi

module_matches_mok() {
    local ko="$1"
    [ -r "${ko}" ] || return 1
    [ -n "${SELECTED_MOK_CERT}" ] && [ -r "${SELECTED_MOK_CERT}" ] || return 1
    command -v openssl >/dev/null 2>&1 || return 1

    local size id_type b0 b1 b2 b3 sig_len payload_len tmpdir rc=0
    size="$(stat -c '%s' "${ko}" 2>/dev/null || echo 0)"
    if [ "${size}" -le 40 ]; then
        return 1
    fi

    # Verify exact 28-byte kernel module signature magic: "~Module signature appended~\n"
    if [ "$(tail -c 28 "${ko}" | od -An -tx1 -v | tr -d ' \n')" != "7e4d6f64756c65207369676e617475726520617070656e6465647e0a" ]; then
        return 1
    fi

    # Parse 12-byte struct module_signature preceding the magic (id_type=2 is PKCS#7).
    read -r _ _ id_type _ _ _ _ _ b0 b1 b2 b3 <<< "$(
        tail -c 40 "${ko}" | head -c 12 | od -An -tu1 -v | tr '\n' ' '
    )" || return 1
    if [ -z "${id_type}" ] || [ -z "${b3}" ] || [ "${id_type}" -ne 2 ]; then
        return 1
    fi
    sig_len=$(( (b0 << 24) | (b1 << 16) | (b2 << 8) | b3 ))
    if [ "${sig_len}" -le 0 ] || [ "${size}" -le $((sig_len + 40)) ]; then
        return 1
    fi
    payload_len=$((size - 40 - sig_len))

    tmpdir="$(mktemp -d)"
    if ! { openssl x509 -inform DER -in "${SELECTED_MOK_CERT}" -out "${tmpdir}/mok.pem" 2>/dev/null \
           || openssl x509 -inform PEM -in "${SELECTED_MOK_CERT}" -out "${tmpdir}/mok.pem" 2>/dev/null; }; then
        rm -rf "${tmpdir}"
        return 1
    fi

    head -c "${payload_len}" "${ko}" > "${tmpdir}/payload"
    tail -c "$((sig_len + 40))" "${ko}" | head -c "${sig_len}" > "${tmpdir}/sig.der"

    openssl cms -verify -binary -inform DER \
        -in "${tmpdir}/sig.der" \
        -content "${tmpdir}/payload" \
        -certfile "${tmpdir}/mok.pem" \
        -nointern -noverify \
        -out /dev/null >/dev/null 2>&1 || rc=$?
    rm -rf "${tmpdir}"
    return "${rc}"
}

# Install freshly built & signed modules from repo if present, and ensure
# required Stage 1 modules verify against the selected MOK before teardown.
SIGN_TARGETS=()
for pair in \
    "${REPO_ROOT}/kernel-open/nvidia_rs.ko:${MOD_DIR}/nvidia_rs.ko" \
    "${REPO_ROOT}/kernel-open/modeset_bridge/nvidia_rs_modeset_bridge.ko:${MOD_DIR}/nvidia_rs_modeset_bridge.ko"; do
    repo_ko="${pair%%:*}"
    inst_ko="${pair#*:}"
    if [ -f "${repo_ko}" ]; then
        if ! module_matches_mok "${repo_ko}"; then
            SIGN_TARGETS+=("${repo_ko}")
        fi
    elif [ -f "${inst_ko}" ]; then
        if ! module_matches_mok "${inst_ko}"; then
            SIGN_TARGETS+=("${inst_ko}")
        fi
    else
        echo "error: required module not found in repo or ${MOD_DIR}: $(basename "${inst_ko}")" >&2
        exit 1
    fi
done
# The stock modules' dependencies (drm helpers, video) are loaded now: a failure stops here, before the modules are
# signed or installed, the display manager is stopped and the running stack is torn down.
if ! nv_rs_load_stock_deps "${DEPS_MODESET}" || ! nv_rs_load_stock_deps "${DEPS_DRM}"; then
    echo "error: the stock modules' dependencies could not be loaded; nothing was replaced or torn down" >&2
    exit 1
fi

# Signing is required unless NV_RS_ALLOW_UNSIGNED=1 on a kernel that loads unsigned modules (nv_rs_unsigned_allowed):
# the replacements are signed and verified against the selected certificate before they are installed, so a missing
# key or a bad signature stops here, before anything is replaced or torn down.
VERIFY_SIGNATURES=1
if [ "${NV_RS_ALLOW_UNSIGNED:-0}" = 1 ]; then
    nv_rs_unsigned_allowed || exit 1
    VERIFY_SIGNATURES=0
    echo "note: NV_RS_ALLOW_UNSIGNED=1: unsigned modules replace the installed ones; a boot entry that enforces" \
        "signatures refuses them" >&2
fi
if [ "${#SIGN_TARGETS[@]}" -gt 0 ]; then
    echo "=== Signing required Stage 1 modules ==="
    nv_rs_sign_modules "${REPO_ROOT}" "${SIGN_TARGETS[@]}"
fi
INSTALL_PAIRS=()
for pair in \
    "${REPO_ROOT}/kernel-open/nvidia_rs.ko:${MOD_DIR}/nvidia_rs.ko" \
    "${REPO_ROOT}/kernel-open/modeset_bridge/nvidia_rs_modeset_bridge.ko:${MOD_DIR}/nvidia_rs_modeset_bridge.ko"; do
    src="${pair%%:*}"
    if [ ! -f "${src}" ]; then
        src="${pair#*:}"
    else
        INSTALL_PAIRS+=("${pair}")
    fi
    if [ "${VERIFY_SIGNATURES}" -eq 1 ] && ! module_matches_mok "${src}"; then
        echo "error: module signature failed verification against ${SELECTED_MOK_CERT:-<none>}: ${src}" >&2
        exit 1
    fi
done
for pair in "${INSTALL_PAIRS[@]}"; do
    install -d -m 0755 "${MOD_DIR}"
    install -m 0644 "${pair%%:*}" "${pair#*:}"
done

GDM_WAS_ACTIVE=0
if nv_rs_dm "${INIT_SYSTEM}" is-active "${DM_SERVICE}"; then
    GDM_WAS_ACTIVE=1
fi

restore_module() { # fails when the module could not be loaded again
    local mod="$1"
    case "${mod}" in
        nvidia_rs_modeset_bridge)
            insmod "${MOD_DIR}/nvidia_rs_modeset_bridge.ko" || return 1
            ;;
        nvidia_modeset)
            insmod "${STOCK_MODESET}" || return 1
            if [ ! -e /dev/nvidia-modeset ]; then
                mknod -m 0666 /dev/nvidia-modeset c 195 254 || true
            else
                chmod 0666 /dev/nvidia-modeset || true
            fi
            ;;
        nvidia_drm)
            insmod "${STOCK_DRM}" modeset=1 || return 1
            ;;
        nvidia_rs_modeset)
            insmod "${MOD_DIR}/nvidia_rs_modeset.ko" || return 1
            if [ -e /dev/nvidia-rs-modeset ] && [ ! -e /dev/nvidia-modeset ]; then
                ln -sf nvidia-rs-modeset /dev/nvidia-modeset || true
            fi
            ;;
        nvidia_rs_drm)
            insmod "${MOD_DIR}/nvidia_rs_drm.ko" modeset=1 compat_drm_name=1 || return 1
            ;;
    esac
}

rollback_teardown() {
    local reason="$1"
    echo "error: teardown failed (${reason}); restoring removed modules..." >&2
    if [ "${UNBOUND_NVIDIA_RS}" -eq 1 ] && [ ! -e "/sys/bus/pci/drivers/nvidia_rs/${PCI_BDF}" ]; then
        echo "${PCI_BDF}" > /sys/bus/pci/drivers/nvidia_rs/bind 2>/dev/null || true
    fi
    local i failed=0
    for (( i=${#REMOVED_MODS[@]}-1; i>=0; i-- )); do
        echo "  restoring ${REMOVED_MODS[$i]}" >&2
        if ! restore_module "${REMOVED_MODS[$i]}"; then
            echo "  failed to restore ${REMOVED_MODS[$i]}" >&2
            failed=1
        fi
    done
    if [ "${failed}" -eq 1 ]; then
        echo "  not restarting ${DM_SERVICE}: the stack is incomplete; boot the stock entry" >&2
    elif [ "${GDM_WAS_ACTIVE}" -eq 1 ]; then
        echo "  restarting ${DM_SERVICE}" >&2
        nv_rs_dm "${INIT_SYSTEM}" start "${DM_SERVICE}" || true
    fi
    exit 1
}

echo "=== 1. Stopping ${DM_SERVICE} ==="
nv_rs_dm "${INIT_SYSTEM}" stop "${DM_SERVICE}" || true

# Give GUI apps a few seconds to release /dev/dri/* and /dev/nvidia*
for _ in $(seq 1 20); do
    if ! lsof /dev/dri/card0 /dev/dri/renderD128 /dev/nvidiactl /dev/nvidia0 /dev/nvidia-modeset >/dev/null 2>&1; then
        break
    fi
    sleep 0.5
done

REMOVED_MODS=()
UNBOUND_NVIDIA_RS=0
echo "=== 2. Unloading Stage 1/2 modules ==="
for mod in nvidia_rs_drm nvidia_rs_modeset nvidia_drm nvidia_modeset nvidia_rs_modeset_bridge; do
    if lsmod | awk '{print $1}' | grep -qx "${mod}"; then
        if ! rmmod "${mod}"; then
            rollback_teardown "rmmod ${mod}"
        fi
        REMOVED_MODS+=("${mod}")
    fi
done

if [ -e "/sys/bus/pci/drivers/nvidia_rs/${PCI_BDF}" ]; then
    if ! echo "${PCI_BDF}" > /sys/bus/pci/drivers/nvidia_rs/unbind; then
        rollback_teardown "unbind ${PCI_BDF}"
    fi
    UNBOUND_NVIDIA_RS=1
fi

if lsmod | awk '{print $1}' | grep -qx "nvidia_rs"; then
    if ! rmmod nvidia_rs; then
        rollback_teardown "rmmod nvidia_rs"
    fi
fi

echo "=== 3. Loading Stage 1 modules ==="
mkdir -p /run/modprobe.d
cat > /run/modprobe.d/nvidia-rs-mask.conf <<'MASK'
install nvidia /bin/true
install nvidia_uvm /bin/true
MASK

modprobe drm_ttm_helper || true
modprobe video || true

insmod "${MOD_DIR}/nvidia_rs.ko" \
    compat_chardev_major=1 \
    pci_target="${PCI_BDF}" \
    runtime_engines=1 \
    "${RELEASE_ARGS[@]}"

if [ ! -e "/sys/bus/pci/drivers/nvidia_rs/${PCI_BDF}" ]; then
    echo "${PCI_BDF}" > /sys/bus/pci/drivers/nvidia_rs/bind 2>/dev/null || true
fi
if [ ! -e "/sys/bus/pci/drivers/nvidia_rs/${PCI_BDF}" ]; then
    echo "error: failed to bind ${PCI_BDF} to nvidia_rs" >&2
    exit 1
fi

chmod 0666 /dev/nvidiactl /dev/nvidia0 2>/dev/null || true
if [ -e /dev/nvidia-rs-uvm ] && [ ! -e /dev/nvidia-uvm ]; then
    ln -sf nvidia-rs-uvm /dev/nvidia-uvm
fi

insmod "${MOD_DIR}/nvidia_rs_modeset_bridge.ko"
insmod "${STOCK_MODESET}"
if [ ! -e /dev/nvidia-modeset ]; then
    mknod -m 0666 /dev/nvidia-modeset c 195 254
else
    chmod 0666 /dev/nvidia-modeset
fi
insmod "${STOCK_DRM}" modeset=1

udevadm trigger --subsystem-match=drm --action=add || true
udevadm trigger --subsystem-match=misc --action=add || true
udevadm settle --timeout=10 || true

echo "=== 4. Starting ${DM_SERVICE} ==="
nv_rs_dm "${INIT_SYSTEM}" start "${DM_SERVICE}"

echo "=== Loaded modules ==="
lsmod | grep -iE 'nvidia|drm'
echo "=== Reload complete ==="
