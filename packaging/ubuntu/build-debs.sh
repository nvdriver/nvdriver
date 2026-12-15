#!/usr/bin/env bash
# Build Ubuntu .deb packages for nvdriver-p102:
#   1. nvdriver-p102-dkms_<ver>_<arch>.deb           (auto-rebuilds on every apt kernel upgrade)
#   2. nvdriver-p102-modules-<kver>_<ver>_<arch>.deb (prebuilt .ko modules for exact kernel <kver>)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

VERSION=""
KVER="$(uname -r)"
OUTDIR="${REPO_ROOT}/target/ubuntu-debs"
BUILD_DKMS=1
BUILD_BIN=1
SKIP_BUILD=0
DEB_ARCH=""

usage() {
  cat <<'EOF'
Usage: packaging/ubuntu/build-debs.sh [options]

Options:
  --version <ver>   Debian package version (default: derived from git tag, e.g. 0.2.0)
  --kver <kver>     Target kernel version for prebuilt modules package (default: uname -r)
  --outdir <dir>    Output directory for .deb files (default: <repo>/target/ubuntu-debs)
  --arch <arch>     Debian architecture (default: dpkg --print-architecture, else amd64)
  --dkms-only       Build only nvdriver-p102-dkms_<ver>_<arch>.deb
  --bin-only        Build only nvdriver-p102-modules-<kver>_<ver>_<arch>.deb
  --skip-build      Reuse existing kernel-open/*.ko when building the binary modules package
  -h, --help        Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)   VERSION="${2:?missing value for --version}"; shift 2 ;;
    --kver)      KVER="${2:?missing value for --kver}"; shift 2 ;;
    --outdir)    OUTDIR="${2:?missing value for --outdir}"; shift 2 ;;
    --arch)      DEB_ARCH="${2:?missing value for --arch}"; shift 2 ;;
    --dkms-only) BUILD_DKMS=1; BUILD_BIN=0; shift ;;
    --bin-only)  BUILD_DKMS=0; BUILD_BIN=1; shift ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    -h|--help)   usage; exit 0 ;;
    *)           echo "ERROR: unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if ! command -v dpkg-deb >/dev/null 2>&1; then
  echo "ERROR: dpkg-deb not found. Run this script on Ubuntu/Debian (apt install dpkg)." >&2
  exit 1
fi

if [ -z "${DEB_ARCH}" ]; then
  if command -v dpkg >/dev/null 2>&1; then
    DEB_ARCH="$(dpkg --print-architecture)"
  else
    DEB_ARCH="amd64"
  fi
fi

derive_version() {
  local raw=""
  if command -v git >/dev/null 2>&1 && git -C "${REPO_ROOT}" rev-parse --git-dir >/dev/null 2>&1; then
    raw="$(git -C "${REPO_ROOT}" describe --tags --exact-match 2>/dev/null || git -C "${REPO_ROOT}" describe --tags --always 2>/dev/null || true)"
  fi
  case "${raw}" in
    release-[0-9]*.[0-9]*)
      local v="${raw#release-}"
      # Normalize 0.2 -> 0.2.0
      if [[ "$v" =~ ^[0-9]+\.[0-9]+$ ]]; then
        printf '%s.0\n' "$v"
      else
        printf '%s\n' "$v"
      fi
      ;;
    v[0-9]*)
      printf '%s\n' "${raw#v}"
      ;;
    [0-9]*)
      printf '%s\n' "${raw}"
      ;;
    *)
      printf '0.2.0+git%s\n' "${raw:-local}"
      ;;
  esac
}

if [ -z "${VERSION}" ]; then
  VERSION="$(derive_version)"
fi
# Sanitize version to strictly valid Debian upstream characters [0-9A-Za-z.+~-].
VERSION="$(printf '%s' "${VERSION}" | sed 's/[^0-9A-Za-z.+~-]/./g')"
if [[ ! "${VERSION}" =~ ^[0-9] ]]; then
  VERSION="0.2.0+${VERSION}"
fi

mkdir -p "${OUTDIR}"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

install_common_files() {
  local root="$1"
  local include_modprobe_conffiles="${2:-1}"
  install -d -m 0755 \
    "${root}/DEBIAN" \
    "${root}/etc/udev/rules.d" \
    "${root}/usr/sbin"

  if [ "${include_modprobe_conffiles}" = "1" ]; then
    install -d -m 0755 \
      "${root}/etc/modprobe.d" \
      "${root}/etc/modules-load.d"
    install -m 0644 "${SCRIPT_DIR}/config/nvdriver-p102.modprobe.conf" \
      "${root}/etc/modprobe.d/nvdriver-p102.conf"
    install -m 0644 "${SCRIPT_DIR}/config/nvdriver-p102.modules-load" \
      "${root}/etc/modules-load.d/nvdriver-p102.conf"
  else
    # Stage templates outside /etc/modprobe.d until dkms-postinst confirms a working
    # nvidia_rs.ko build so a failed DKMS build never leaves stock nvidia blacklisted.
    install -d -m 0755 "${root}/usr/share/nvdriver-p102"
    install -m 0644 "${SCRIPT_DIR}/config/nvdriver-p102.modprobe.conf" \
      "${root}/usr/share/nvdriver-p102/nvdriver-p102.modprobe.conf"
    install -m 0644 "${SCRIPT_DIR}/config/nvdriver-p102.modules-load" \
      "${root}/usr/share/nvdriver-p102/nvdriver-p102.modules-load"
  fi

  install -m 0644 "${SCRIPT_DIR}/config/70-nvdriver-p102.rules" \
    "${root}/etc/udev/rules.d/70-nvdriver-p102.rules"
  install -m 0755 "${SCRIPT_DIR}/scripts/nvdriver-p102-ctl" \
    "${root}/usr/sbin/nvdriver-p102-ctl"
}

stage_dkms_source() {
  local dst="$1"
  install -d -m 0755 "${dst}" "${dst}/src" "${dst}/tools" "${dst}/reports"

  # Top-level build files required by `make modules`.
  local f
  for f in Makefile utils.mk version.mk rust-toolchain.toml Cargo.toml LICENSE NOTICE.txt; do
    [ -f "${REPO_ROOT}/${f}" ] && install -m 0644 "${REPO_ROOT}/${f}" "${dst}/${f}"
  done

  # Rust sources (`src/common` + `src/nvidia`).
  cp -a "${REPO_ROOT}/src/common" "${dst}/src/common"
  cp -a "${REPO_ROOT}/src/nvidia" "${dst}/src/nvidia"

  # Kernel C shims & Kbuild (pruned of build artifacts).
  cp -a "${REPO_ROOT}/kernel-open" "${dst}/kernel-open"
  find "${dst}/kernel-open" \( \
    -name '*.o' -o -name '*.ko' -o -name '*.mod' -o -name '*.mod.c' -o \
    -name '*.cmd' -o -name '.*.cmd' -o -name '*.a' -o -name '*.rlib' -o \
    -name 'nv-rust.o_binary' -o -name 'Module.symvers' -o -name 'modules.order' -o \
    -name '*.symversions' -o -name '*.dwo' \
  \) -delete
  rm -rf "${dst}/kernel-open/.tmp_versions"

  # Build & verification scripts invoked by `make modules` / `utils.mk`.
  install -m 0755 "${REPO_ROOT}/tools/prepare_kernel_archive.py" "${dst}/tools/prepare_kernel_archive.py"
  install -m 0755 "${REPO_ROOT}/tools/check_kernel_module.py" "${dst}/tools/check_kernel_module.py"
  install -m 0755 "${REPO_ROOT}/tools/timer-timeout-build-product.py" "${dst}/tools/timer-timeout-build-product.py"

  # DKMS metadata and root-safe Rust build wrapper.
  sed "s|@PACKAGE_VERSION@|${VERSION}|g" "${SCRIPT_DIR}/dkms.conf.in" > "${dst}/dkms.conf"
  chmod 0644 "${dst}/dkms.conf"
  install -m 0755 "${SCRIPT_DIR}/dkms-build.sh" "${dst}/dkms-build.sh"
}

BUILT_DEBS=()

if [ "${BUILD_DKMS}" = "1" ]; then
  echo "== Building nvdriver-p102-dkms_${VERSION}_${DEB_ARCH}.deb =="
  DKMS_ROOT="${WORK}/nvdriver-p102-dkms"
  install_common_files "${DKMS_ROOT}" 0
  install -d -m 0755 "${DKMS_ROOT}/etc/default"
  install -m 0644 "${SCRIPT_DIR}/config/nvdriver-p102.default" "${DKMS_ROOT}/etc/default/nvdriver-p102"

  stage_dkms_source "${DKMS_ROOT}/usr/src/nvdriver-p102-${VERSION}"

  INSTALLED_KB="$(du -sk "${DKMS_ROOT}" | awk '{print $1}')"
  cat > "${DKMS_ROOT}/DEBIAN/control" <<EOF
Package: nvdriver-p102-dkms
Version: ${VERSION}
Section: kernel
Priority: optional
Architecture: ${DEB_ARCH}
Maintainer: nvdriver-p102 Maintainers <noreply@localhost>
Installed-Size: ${INSTALLED_KB}
Depends: dkms, build-essential, python3, kmod, binutils, linux-headers-generic | linux-headers-amd64 | linux-headers
Provides: nvdriver-p102
Conflicts: nvdriver-p102-modules
Description: Open-source Rust GPU driver for NVIDIA P102-100 (DKMS)
 Automatically builds and installs the nvdriver Rust/C kernel modules
 (nvidia_rs.ko + companions) via DKMS whenever Ubuntu installs a new kernel.
 Includes P102-100 (10de:1b07) 5-FBP GDDR5X 5508 MHz MCLK, Boost 3.0 + INA3221
 power telemetry, live PMU fan curve control, P8 idle clocks, and cold-boot
 DevInit POST support.
EOF

  cat > "${DKMS_ROOT}/DEBIAN/conffiles" <<'EOF'
/etc/default/nvdriver-p102
/etc/udev/rules.d/70-nvdriver-p102.rules
EOF

  sed "s|@PACKAGE_VERSION@|${VERSION}|g" "${SCRIPT_DIR}/scripts/dkms-postinst" > "${DKMS_ROOT}/DEBIAN/postinst"
  sed "s|@PACKAGE_VERSION@|${VERSION}|g" "${SCRIPT_DIR}/scripts/dkms-prerm" > "${DKMS_ROOT}/DEBIAN/prerm"
  cp "${SCRIPT_DIR}/scripts/dkms-postrm" "${DKMS_ROOT}/DEBIAN/postrm"
  chmod 0755 "${DKMS_ROOT}/DEBIAN/postinst" "${DKMS_ROOT}/DEBIAN/prerm" "${DKMS_ROOT}/DEBIAN/postrm"

  DKMS_DEB="${OUTDIR}/nvdriver-p102-dkms_${VERSION}_${DEB_ARCH}.deb"
  dpkg-deb --root-owner-group --build "${DKMS_ROOT}" "${DKMS_DEB}"
  BUILT_DEBS+=("${DKMS_DEB}")
fi

if [ "${BUILD_BIN}" = "1" ]; then
  echo "== Building nvdriver-p102-modules-${KVER}_${VERSION}_${DEB_ARCH}.deb =="
  KSRC="/lib/modules/${KVER}/build"
  if [ "${SKIP_BUILD}" = "0" ]; then
    if [ ! -d "${KSRC}" ]; then
      echo "ERROR: kernel headers not found at ${KSRC}. Install linux-headers-${KVER} or pass --dkms-only." >&2
      exit 1
    fi
    (
      cd "${REPO_ROOT}"
      "${SCRIPT_DIR}/dkms-build.sh" "${KVER}" "${KSRC}"
    )
  fi

  if [ ! -f "${REPO_ROOT}/kernel-open/nvidia_rs.ko" ]; then
    echo "ERROR: ${REPO_ROOT}/kernel-open/nvidia_rs.ko not found (cannot build binary package)." >&2
    exit 1
  fi

  # Verify vermagic matches requested KVER for every packaged .ko so mismatched modules are never shipped.
  BIN_ROOT="${WORK}/nvdriver-p102-modules"
  install_common_files "${BIN_ROOT}"
  MOD_DIR="${BIN_ROOT}/lib/modules/${KVER}/updates/nvdriver-p102"
  install -d -m 0755 "${MOD_DIR}"
  for ko in nvidia_rs.ko nvidia_rs_modeset.ko nvidia_rs_drm.ko nvidia_rs_peermem.ko; do
    if [ -f "${REPO_ROOT}/kernel-open/${ko}" ]; then
      MOD_VERMAGIC="$(/sbin/modinfo -F vermagic "${REPO_ROOT}/kernel-open/${ko}" 2>/dev/null || modinfo -F vermagic "${REPO_ROOT}/kernel-open/${ko}")"
      case "${MOD_VERMAGIC}" in
        "${KVER} "*) ;;
        *)
          echo "ERROR: ${ko} vermagic ('${MOD_VERMAGIC}') does not match --kver '${KVER}'." >&2
          exit 1
          ;;
      esac
      install -m 0644 "${REPO_ROOT}/kernel-open/${ko}" "${MOD_DIR}/${ko}"
    fi
  done

  INSTALLED_KB="$(du -sk "${BIN_ROOT}" | awk '{print $1}')"
  cat > "${BIN_ROOT}/DEBIAN/control" <<EOF
Package: nvdriver-p102-modules-${KVER}
Version: ${VERSION}
Section: kernel
Priority: optional
Architecture: ${DEB_ARCH}
Maintainer: nvdriver-p102 Maintainers <noreply@localhost>
Installed-Size: ${INSTALLED_KB}
Depends: linux-image-${KVER} | linux-image-unsigned-${KVER}, kmod
Provides: nvdriver-p102, nvdriver-p102-modules
Conflicts: nvdriver-p102-dkms
Description: Prebuilt Rust GPU driver modules for NVIDIA P102-100 (kernel ${KVER})
 Prebuilt, statically verified nvidia_rs kernel modules for Ubuntu kernel ${KVER}.
 Requires no compiler, Rust toolchain, or kernel headers on the target host.
 For automatic rebuilds across future Ubuntu kernel upgrades, install
 nvdriver-p102-dkms instead.
EOF

  cat > "${BIN_ROOT}/DEBIAN/conffiles" <<'EOF'
/etc/modprobe.d/nvdriver-p102.conf
/etc/modules-load.d/nvdriver-p102.conf
/etc/udev/rules.d/70-nvdriver-p102.rules
EOF

  sed "s|@TARGET_KVER@|${KVER}|g" "${SCRIPT_DIR}/scripts/bin-postinst" > "${BIN_ROOT}/DEBIAN/postinst"
  sed "s|@TARGET_KVER@|${KVER}|g" "${SCRIPT_DIR}/scripts/bin-postrm" > "${BIN_ROOT}/DEBIAN/postrm"
  chmod 0755 "${BIN_ROOT}/DEBIAN/postinst" "${BIN_ROOT}/DEBIAN/postrm"

  BIN_DEB="${OUTDIR}/nvdriver-p102-modules-${KVER}_${VERSION}_${DEB_ARCH}.deb"
  dpkg-deb --root-owner-group --build "${BIN_ROOT}" "${BIN_DEB}"
  BUILT_DEBS+=("${BIN_DEB}")
fi

(
  cd "${OUTDIR}"
  sha256sum "${BUILT_DEBS[@]##*/}" > SHA256SUMS
)

echo ""
echo "== Built Ubuntu packages =="
ls -lh "${BUILT_DEBS[@]}"
echo ""
cat "${OUTDIR}/SHA256SUMS"
