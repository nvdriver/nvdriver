#!/usr/bin/env bash
# DKMS build wrapper for nvdriver-p102.
#
# Ubuntu's /etc/kernel/postinst.d/dkms runs as root with a minimal PATH and
# HOME=/root. This wrapper discovers a Rust compiler that has the bare-metal
# kernel target (x86_64-unknown-none / aarch64-unknown-none) installed, adapts
# automatically to the target kernel's .config via utils.mk, and enforces the
# check_kernel_module.py static verification gate before DKMS installs the .ko.
set -euo pipefail

if [ "${1:-}" = "--clean" ]; then
  shift
  rm -rf target/kernel-rlib target/build-product \
    kernel-open/nvidia/nv-rust.o_binary \
    kernel-open/nvidia/libnv_rs_kernel.a \
    kernel-open/nvidia/libnv_rs_kernel.kernel.a \
    kernel-open/nvidia/libnv_rs_abi.rlib \
    kernel-open/nvidia/libnv_rs_core.rlib \
    kernel-open/.tmp_versions
  find kernel-open \( -name '*.o' -o -name '*.ko' -o -name '*.mod' -o -name '*.mod.c' -o -name '*.cmd' -o -name '.*.cmd' -o -name 'Module.symvers' -o -name 'modules.order' \) -delete 2>/dev/null || true
  exit 0
fi

KVER="${1:-$(uname -r)}"
KSRC="${2:-/lib/modules/${KVER}/build}"

if [ -r /etc/default/nvdriver-p102 ]; then
  # shellcheck disable=SC1091
  . /etc/default/nvdriver-p102
fi

ARCH_NAME="$(uname -m)"
case "${ARCH_NAME}" in
  aarch64|arm64) RUST_TARGET="aarch64-unknown-none" ;;
  *)             RUST_TARGET="x86_64-unknown-none" ;;
esac

PINNED_CHANNEL=""
if [ -r rust-toolchain.toml ]; then
  PINNED_CHANNEL="$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' rust-toolchain.toml | head -n1)"
fi

rustc_supports_target() {
  local bin="$1"
  [ -x "$bin" ] || return 1
  local sysroot
  sysroot="$("$bin" --print sysroot 2>/dev/null || true)"
  [ -n "$sysroot" ] || return 1
  compgen -G "${sysroot}/lib/rustlib/${RUST_TARGET}/lib/libcore-*.rlib" >/dev/null 2>&1
}

find_rustc() {
  local cand

  # 1. Explicit override from /etc/default/nvdriver-p102 or environment.
  if [ -n "${NVDRIVER_RUSTC:-}" ]; then
    if rustc_supports_target "${NVDRIVER_RUSTC}"; then
      printf '%s\n' "${NVDRIVER_RUSTC}"
      return 0
    fi
    echo "nvdriver-p102: configured NVDRIVER_RUSTC=${NVDRIVER_RUSTC} lacks target ${RUST_TARGET}" >&2
    return 1
  fi

  # 2. Direct pinned toolchain binaries in common rustup homes (avoids rustup proxy HOME issues).
  local -a rustup_roots=()
  [ -n "${RUSTUP_HOME:-}" ] && rustup_roots+=("${RUSTUP_HOME}")
  rustup_roots+=(
    /opt/nvdriver-rust/rustup
    /usr/local/rustup
    /root/.rustup
  )
  local d
  for d in /home/*/.rustup; do
    [ -d "$d" ] && rustup_roots+=("$d")
  done

  if [ -n "${PINNED_CHANNEL}" ]; then
    for d in "${rustup_roots[@]}"; do
      for cand in "${d}/toolchains/${PINNED_CHANNEL}"*/bin/rustc; do
        if rustc_supports_target "$cand"; then
          printf '%s\n' "$cand"
          return 0
        fi
      done
    done
  fi

  # 3. Any installed rustup toolchain with the bare-metal kernel target.
  for d in "${rustup_roots[@]}"; do
    for cand in "${d}/toolchains/"*/bin/rustc; do
      if rustc_supports_target "$cand"; then
        printf '%s\n' "$cand"
        return 0
      fi
    done
  done

  # 4. System PATH fallback (/usr/bin/rustc, /usr/local/bin/rustc).
  for cand in "$(command -v rustc 2>/dev/null || true)" /usr/local/bin/rustc /usr/bin/rustc; do
    if [ -n "$cand" ] && rustc_supports_target "$cand"; then
      printf '%s\n' "$cand"
      return 0
    fi
  done

  return 1
}

RUSTC_BIN="$(find_rustc || true)"
if [ -z "${RUSTC_BIN}" ]; then
  cat >&2 <<EOF
ERROR: nvdriver-p102 could not find a rustc with target '${RUST_TARGET}'.
Install the pinned toolchain (recommended) or configure NVDRIVER_RUSTC in /etc/default/nvdriver-p102:
  rustup toolchain install ${PINNED_CHANNEL:-1.100.0} --profile minimal --target ${RUST_TARGET}
EOF
  exit 1
fi

export PATH="/usr/sbin:/sbin:/usr/bin:/bin:${PATH:-}"
JOBS="${NVDRIVER_BUILD_JOBS:-$(nproc 2>/dev/null || echo 4)}"

echo "nvdriver-p102: building for kernel ${KVER} using ${RUSTC_BIN} (${RUST_TARGET}, -j${JOBS})"

# Ensure no cached Rust rlibs from a different kernel .config leak into this build,
# and ensure reports/ exists for tools/check_kernel_module.py's JSON report write.
mkdir -p reports
rm -rf target/kernel-rlib kernel-open/nvidia/nv-rust.o_binary \
  kernel-open/nvidia/libnv_rs_kernel.a kernel-open/nvidia/libnv_rs_kernel.kernel.a

make -j"${JOBS}" \
  RUSTC="${RUSTC_BIN}" \
  KERNEL_UNAME="${KVER}" \
  KERNEL_SOURCES="${KSRC}" \
  KERNEL_OUTPUT="${KSRC}" \
  modules
