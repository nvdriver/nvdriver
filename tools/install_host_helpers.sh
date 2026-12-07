#!/bin/bash
# SPDX-License-Identifier: MIT
# Sourced by install.sh. Separate the shared-host policy from the build and
# hardware operations so it can be tested without loading modules or mounting.
nvdriver_default_char_aliases() {
  if [ "$1" = "0" ] && [ "$2" = "0" ]; then
    printf '0\n'
  else
    printf '1\n'
  fi
}

nvdriver_stop_persistenced() {
  PERSISTENCED_WAS_ACTIVE=0
  # A stock-owned daemon belongs to the existing driver in coexistence mode.
  if [ "$1" = "1" ]; then
    if systemctl is-active --quiet nvidia-persistenced 2>/dev/null; then
      PERSISTENCED_WAS_ACTIVE=1
    fi
    sudo systemctl stop nvidia-persistenced 2>/dev/null || true
  fi
}

nvdriver_owns_devnode_mount() {
  local dst="$1" root="$2" src="" src_identity dst_identity name index
  name=$(basename -- "$dst")
  case "$name" in
    nvidiactl) src="$root/nvidia-rs-rmapi-ctl" ;;
    nvidia-uvm) src="$root/nvidia-rs-uvm" ;;
    nvidia-modeset) src="$root/nvidia-rs-modeset" ;;
    nvidia[0-9]*)
      index=$(printf "%s" "$name" | cut -c7-)
      [[ "$index" =~ ^[0-9]+$ ]] || return 1
      src="$root/nvidia-rs-rmapi-gpu$index" ;;
    *) return 1 ;;
  esac
  # A bind mount exposes the same filesystem object, not just the same rdev.
  # Unknown/stale sources are deliberately not treated as ours.
  [ -c "$src" ] && [ -c "$dst" ] || return 1
  src_identity=$(stat -Lc '%d:%i' -- "$src") || return 1
  dst_identity=$(stat -Lc '%d:%i' -- "$dst") || return 1
  [ "$src_identity" = "$dst_identity" ]
}

nvdriver_detach_install_nodes() {
  local root="$1" bind_nodes="$2" unload_stock="$3" f
  for f in "$root"/nvidia[0-9]* "$root"/nvidiactl "$root"/nvidia-uvm "$root"/nvidia-modeset; do
    mountpoint -q "$f" 2>/dev/null || continue
    # Full replacement retains the existing behavior; coexistence detaches
    # only a mount whose live source is provably an nvdriver node.
    if { [ "$bind_nodes" != "0" ] || [ "$unload_stock" != "0" ]; } ||
      nvdriver_owns_devnode_mount "$f" "$root"; then
      sudo umount "$f" 2>/dev/null || true
    fi
  done
}

nvdriver_udev_rules() {
  local aliases="$1"
  cat <<'EOF'
# Managed by nvdriver ./install.sh (set CONFIGURE_UDEV=0 to opt out)
# Note: /dev/nvidia* symlinks are intentionally omitted because nvidia-ctk cdi generate skips
# symlinks (#158); nvdriver-devnodes.service creates real bind mounts at boot.
EOF
  if [ "$aliases" = "1" ]; then
    cat <<'EOF'
# /dev/char/195:* symlinks are published so NVML char-major-195 lookups succeed (#178).
KERNEL=="nvidia-rs-rmapi-ctl", MODE="0666", SYMLINK+="char/195:255"
KERNEL=="nvidia-rs-uvm", MODE="0666", SYMLINK+="char/504:0"
KERNEL=="nvidia-rs-modeset", MODE="0666", SYMLINK+="char/195:254"
KERNEL=="nvidia-rs-rmapi-gpu[0-9]*", MODE="0666", SYMLINK+="char/195:%n"
EOF
  else
    cat <<'EOF'
# Coexistence: keep permissions, but do not claim stock driver's /dev/char aliases.
KERNEL=="nvidia-rs-rmapi-ctl", MODE="0666"
KERNEL=="nvidia-rs-uvm", MODE="0666"
KERNEL=="nvidia-rs-modeset", MODE="0666"
KERNEL=="nvidia-rs-rmapi-gpu[0-9]*", MODE="0666"
EOF
  fi
  cat <<'EOF'
# Standalone DRM KMS/render nodes exposed by nvidia_rs_drm
SUBSYSTEM=="drm", KERNEL=="card[0-9]*", DRIVERS=="nvidia_rs", MODE="0660"
SUBSYSTEM=="drm", KERNEL=="renderD[0-9]*", DRIVERS=="nvidia_rs", MODE="0666"
SUBSYSTEM=="drm", KERNEL=="card[0-9]*|renderD[0-9]*", DRIVERS=="nvidia_rs", TEST!="/etc/udev/rules.d/62-nvdriver-dev.rules", TEST!="/run/udev/rules.d/62-nvdriver-dev.rules", TAG+="uaccess"
EOF
}

# A permission-only policy must be adopted before any new nvdriver device
# event. Do not silently keep a stale stock-alias-publishing udev policy.
# If a prior replacement install left nvdriver loaded, do not assume an
# active persistence daemon belongs to stock. This is a conservative preflight
# for an ambiguous live transition, not a restriction on fresh coexistence.
nvdriver_guard_live_persistence() {
  local unload_stock="$1" module_root="$2"
  if [ "$unload_stock" = "0" ] && [ -d "$module_root/nvidia_rs" ] &&
     systemctl is-active --quiet nvidia-persistenced 2>/dev/null; then
    echo "ABORT: nvdriver is already loaded and persistence is active; ownership must be resolved before teardown." >&2
    echo "Verify the daemon holds no nvdriver device references and use an independently prepared idle test environment before retrying." >&2
    return 1
  fi
  return 0
}

# Hold the existing policy-directory inode for the entire cooperating
# installer transition. No lock file creation, chmod or privileged shell.
nvdriver_lock_udev() {
  exec {NVDRIVER_UDEV_LOCK_FD}<"$1" || return 1
  if ! flock -n "$NVDRIVER_UDEV_LOCK_FD"; then
    echo "ABORT: another nvdriver policy transition is active." >&2
    exec {NVDRIVER_UDEV_LOCK_FD}<&-
    return 1
  fi
}

nvdriver_finish_udev() {
  local action="$1" current
  [ -n "${NVDRIVER_UDEV_BACKUP:-}" ] || return 0
  if [ "$action" = rollback ]; then
    current=$(sudo sha256sum -- "$NVDRIVER_UDEV_RULES") || return 1
    if [ "$(printf %s "$current" | cut -d " " -f 1)" != "$NVDRIVER_UDEV_NEXT_SHA" ] || sudo test -L "$NVDRIVER_UDEV_RULES"; then
      echo "ABORT: policy changed outside this transition; retained $NVDRIVER_UDEV_BACKUP" >&2
      return 1
    fi
    if [ "$NVDRIVER_UDEV_HAD_PRIOR" = 1 ]; then
      sudo mv -T -- "$NVDRIVER_UDEV_BACKUP/prior" "$NVDRIVER_UDEV_RULES" || return 1
    else
      sudo rm -- "$NVDRIVER_UDEV_RULES" || return 1
    fi
    sudo udevadm control --reload-rules || echo "WARN: restored policy reload failed; verify daemon adoption." >&2
  elif [ "$action" = commit ]; then
    if [ "$NVDRIVER_UDEV_HAD_PRIOR" = 1 ]; then
      sudo rm -- "$NVDRIVER_UDEV_BACKUP/prior" || return 1
    fi
  else
    return 1
  fi
  sudo rmdir -- "$NVDRIVER_UDEV_BACKUP" || echo "WARN: retained backup $NVDRIVER_UDEV_BACKUP" >&2
  NVDRIVER_UDEV_BACKUP=
}

nvdriver_configure_udev() {
  local aliases="$1" rules="$2" retain="${3:-commit}" backup had_prior=0 digest
  # Respect administrator masks and custom symlinks. Never activate rules
  # by replacing a symlink (including /dev/null) with a regular file.
  if sudo test -L "$rules"; then
    echo "ABORT: existing udev policy is a symlink; preserve it and resolve policy explicitly." >&2
    return 1
  fi
  [ -z "${NVDRIVER_UDEV_BACKUP:-}" ] || return 1
  backup=$(sudo mktemp -d -- "$(dirname -- "$rules")/.nvdriver-policy.XXXXXXXX") || return 1
  if sudo test -e "$rules"; then
    if ! sudo cp -a -- "$rules" "$backup/prior"; then
      echo "ABORT: could not preserve prior udev policy; retained $backup" >&2
      return 1
    fi
    had_prior=1
  fi
  if ! nvdriver_udev_rules "$aliases" | sudo tee "$backup/next" >/dev/null ||
     ! sudo chmod 0644 "$backup/next"; then
    echo "ABORT: udev policy staging failed; retained $backup" >&2
    return 1
  fi
  digest=$(sudo sha256sum -- "$backup/next") || return 1
  if sudo test -L "$rules" || ! sudo mv -T -- "$backup/next" "$rules"; then
    echo "ABORT: udev policy publication failed; retained $backup" >&2
    return 1
  fi
  NVDRIVER_UDEV_BACKUP="$backup"
  NVDRIVER_UDEV_RULES="$rules"
  NVDRIVER_UDEV_HAD_PRIOR="$had_prior"
  NVDRIVER_UDEV_NEXT_SHA=$(printf %s "$digest" | cut -d " " -f 1)
  if ! sudo udevadm control --reload-rules; then
    if [ "$aliases" = "0" ]; then
      nvdriver_finish_udev rollback || echo "ABORT: rollback failed; inspect retained $backup" >&2
      return 1
    fi
    echo "WARN: udev rule reload failed; verify device permissions." >&2
  fi
  if [ "$retain" != retain ]; then
    nvdriver_finish_udev commit || return 1
  fi
  return 0
}

# Parse once using shell whitespace splitting, not shell evaluation or globbing.
# Loading and verification consume the same literal argument vector.
nvdriver_parse_modprobe_args() {
  local normalized
  normalized=$(printf %s "$1" | tr '\n' ' ') || return 1
  IFS=$' \t\n' read -r -a nvdriver_modprobe_args <<< "$normalized"
}

# Read-only ownership check, not a transfer of PCI ownership.
nvdriver_verify_target() {
  local pci_root="$1" bdf="$2" driver
  [[ "$bdf" =~ ^[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-1][0-9a-fA-F]\.[0-7]$ ]] || return 1
  bdf=$(printf %s "$bdf" | tr A-F a-f)
  driver=$(readlink -f -- "$pci_root/devices/$bdf/driver") || return 1
  [ "$driver" = "$pci_root/drivers/nvidia_rs" ] && [ -d "$driver" ]
}
