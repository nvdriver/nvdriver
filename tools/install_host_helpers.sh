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
# Standalone DRM KMS/render nodes exposed by nvidia_rs_drm. The PCI driver name
# is "nvidia" when nvdriver owns it (else "nvidia_rs"), so match only those two
# names, not the nvidia_rs_gv11b platform driver, and confirm the driver's module
# target: a coexisting stock nvidia GPU keeps its own udev rules.
SUBSYSTEM=="drm", KERNEL=="card[0-9]*", DRIVERS=="nvidia|nvidia_rs", PROGRAM="/usr/bin/readlink -f /sys$devpath/device/driver/module", RESULT=="*/nvidia_rs", MODE="0660"
SUBSYSTEM=="drm", KERNEL=="renderD[0-9]*", DRIVERS=="nvidia|nvidia_rs", PROGRAM="/usr/bin/readlink -f /sys$devpath/device/driver/module", RESULT=="*/nvidia_rs", MODE="0666"
SUBSYSTEM=="drm", KERNEL=="card[0-9]*|renderD[0-9]*", DRIVERS=="nvidia|nvidia_rs", PROGRAM="/usr/bin/readlink -f /sys$devpath/device/driver/module", RESULT=="*/nvidia_rs", TEST!="/etc/udev/rules.d/62-nvdriver-dev.rules", TEST!="/run/udev/rules.d/62-nvdriver-dev.rules", TAG+="uaccess"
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
  local action="$1" current displaced
  [ -n "${NVDRIVER_UDEV_BACKUP:-}" ] || return 0
  if [ "$action" = rollback ]; then
    # The staged inode remains linked in the private directory. It lets
    # the EXIT trap recognize publication even before the flag is assigned.
    if [ "$NVDRIVER_UDEV_PUBLISHED" = 0 ] &&
       { sudo test -L "$NVDRIVER_UDEV_RULES" ||
         ! sudo test "$NVDRIVER_UDEV_RULES" -ef "$NVDRIVER_UDEV_BACKUP/next"; }; then
      nvdriver_restore_unpublished
      return 1
    fi
    displaced="$NVDRIVER_UDEV_BACKUP/displaced"
    # Preserve the actual directory entry we remove. A non-cooperating
    # administrator can replace the file after the first digest check.
    # Never overwrite a newly published entry when restoring either file.
    if ! sudo test -e "$displaced" && ! sudo test -L "$displaced"; then
      if sudo test -L "$NVDRIVER_UDEV_RULES" || ! sudo test -f "$NVDRIVER_UDEV_RULES" ||
         ! sudo test "$NVDRIVER_UDEV_RULES" -ef "$NVDRIVER_UDEV_BACKUP/next"; then
        echo "ABORT: policy changed outside this transition; retained $NVDRIVER_UDEV_BACKUP" >&2
        return 1
      fi
      current=$(sudo sha256sum -- "$NVDRIVER_UDEV_RULES") || return 1
      if [ "$(printf %s "$current" | cut -d " " -f 1)" != "$NVDRIVER_UDEV_NEXT_SHA" ]; then
        echo "ABORT: policy changed outside this transition; retained $NVDRIVER_UDEV_BACKUP" >&2
        return 1
      fi
      # Both paths reside on the same filesystem; the destination is private.
      sudo mv -T -- "$NVDRIVER_UDEV_RULES" "$displaced" || return 1
    fi
    if sudo test -L "$displaced" || ! sudo test -f "$displaced" ||
       ! sudo test "$displaced" -ef "$NVDRIVER_UDEV_BACKUP/next" ||
       ! current=$(sudo sha256sum -- "$displaced") ||
       [ "$(printf %s "$current" | cut -d " " -f 1)" != "$NVDRIVER_UDEV_NEXT_SHA" ]; then
      # Link is a no-clobber filesystem operation. Preserve the displaced
      # entry even if another writer already recreated the live name.
      sudo ln -P -T -- "$displaced" "$NVDRIVER_UDEV_RULES" ||
        echo "WARN: could not restore displaced policy; recover it from $displaced" >&2
      sudo udevadm control --reload-rules || true
      echo "ABORT: displaced policy was not ours; retained $NVDRIVER_UDEV_BACKUP" >&2
      return 1
    fi
    if [ "$NVDRIVER_UDEV_HAD_PRIOR" = 1 ]; then
      sudo ln -P -T -- "$NVDRIVER_UDEV_BACKUP/publication-prior" "$NVDRIVER_UDEV_RULES" || {
        echo "ABORT: live policy recreated during rollback; retained $NVDRIVER_UDEV_BACKUP" >&2
        return 1
      }
      sudo rm -- "$NVDRIVER_UDEV_BACKUP/prior" "$NVDRIVER_UDEV_BACKUP/publication-prior" || return 1
    elif sudo test -e "$NVDRIVER_UDEV_RULES" || sudo test -L "$NVDRIVER_UDEV_RULES"; then
      echo "ABORT: live policy recreated during rollback; retained $NVDRIVER_UDEV_BACKUP" >&2
      return 1
    fi
    sudo rm -- "$displaced" || return 1
    sudo udevadm control --reload-rules || echo "WARN: restored policy reload failed; verify daemon adoption." >&2
  elif [ "$action" = commit ]; then
    if [ "$NVDRIVER_UDEV_HAD_PRIOR" = 1 ]; then
      sudo rm -- "$NVDRIVER_UDEV_BACKUP/prior" "$NVDRIVER_UDEV_BACKUP/publication-prior" || return 1
    fi
  else
    return 1
  fi
  sudo rm -- "$NVDRIVER_UDEV_BACKUP/next" || return 1
  sudo rmdir -- "$NVDRIVER_UDEV_BACKUP" || echo "WARN: retained backup $NVDRIVER_UDEV_BACKUP" >&2
  NVDRIVER_UDEV_BACKUP=
}

# Never overwrite a concurrent writer when restoring an entry displaced
# before publication. Keep all evidence if the live name is occupied.
nvdriver_restore_unpublished() {
  local prior="$NVDRIVER_UDEV_BACKUP/publication-prior"
  if sudo test -e "$prior" || sudo test -L "$prior"; then
    if sudo test "$prior" -ef "$NVDRIVER_UDEV_RULES" &&
       ! sudo test -L "$prior" && ! sudo test -L "$NVDRIVER_UDEV_RULES"; then
      :
    elif ! sudo ln -P -T -- "$prior" "$NVDRIVER_UDEV_RULES"; then
      echo "WARN: cannot restore displaced policy without overwriting; recover from $prior" >&2
    fi
    sudo udevadm control --reload-rules || true
  fi
  echo "ABORT: policy publication incomplete; retained $NVDRIVER_UDEV_BACKUP" >&2
  NVDRIVER_UDEV_BACKUP=
}

nvdriver_dev_rule_stale() {
  [ -e "$1" ] || [ -L "$1" ] || return 1
  grep -Fq 'DRIVERS=="nvidia_rs"' "$1" 2>/dev/null &&
    ! grep -Fq 'DRIVERS=="nvidia|nvidia_rs"' "$1" 2>/dev/null
}

# udev(7): rules files with identical filenames replace each other; /etc has
# higher priority than /run. Only the effective file can apply to new nodes.
nvdriver_dev_rule_effective() {
  local etc="${1:-/etc/udev/rules.d}" run="${2:-/run/udev/rules.d}" rule
  for rule in "$etc/62-nvdriver-dev.rules" "$run/62-nvdriver-dev.rules"; do
    if [ -e "$rule" ] || [ -L "$rule" ]; then
      printf '%s\n' "$rule"
      return 0
    fi
  done
  return 1
}

# The normal policy gives the private DRM render node mode 0666. An older
# development rule matches only "nvidia_rs", so it would miss nodes from an
# nvdriver registered as "nvidia" and leave them world-accessible.
nvdriver_check_dev_rules() {
  local etc="${1:-/etc/udev/rules.d}" run="${2:-/run/udev/rules.d}" rule
  rule=$(nvdriver_dev_rule_effective "$etc" "$run") || return 0
  if nvdriver_dev_rule_stale "$rule"; then
    if [ "$rule" = "$run/62-nvdriver-dev.rules" ]; then
      echo "ABORT: effective development rule $rule matches only nvidia_rs; run: sh tools/dev_mode.sh on (installs /etc/udev/rules.d/62-nvdriver-dev.rules, which overrides /run)" >&2
    else
      echo "ABORT: effective development rule $rule matches only nvidia_rs; run: sh tools/dev_mode.sh on" >&2
    fi
    return 1
  fi
  return 0
}

nvdriver_configure_udev() {
  local aliases="$1" rules="$2" retain="${3:-commit}" backup had_prior=0 digest prior_identity current_identity
  nvdriver_check_dev_rules || return 1
  # Respect administrator masks and custom symlinks. Never activate rules
  # by replacing a symlink (including /dev/null) with a regular file.
  if sudo test -L "$rules"; then
    echo "ABORT: existing udev policy is a symlink; preserve it and resolve policy explicitly." >&2
    return 1
  fi
  [ -z "${NVDRIVER_UDEV_BACKUP:-}" ] || return 1
  backup=$(sudo mktemp -d -- "$(dirname -- "$rules")/.nvdriver-policy.XXXXXXXX") || return 1
  if sudo test -e "$rules"; then
    if ! sudo test -f "$rules" || sudo test -L "$rules" ||
       ! prior_identity=$(sudo stat -c '%d:%i:%f:%u:%g:%s:%y' -- "$rules") ||
       ! sudo cp -a -- "$rules" "$backup/prior" ||
       sudo test -L "$backup/prior" || ! sudo test -f "$backup/prior"; then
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
  # Arm rollback before moving the live entry or linking the staged inode.
  # A signal immediately after either operation sees complete metadata.
  NVDRIVER_UDEV_RULES="$rules"
  NVDRIVER_UDEV_HAD_PRIOR="$had_prior"
  NVDRIVER_UDEV_NEXT_SHA=$(printf %s "$digest" | cut -d " " -f 1)
  NVDRIVER_UDEV_PUBLISHED=0
  NVDRIVER_UDEV_BACKUP="$backup"
  if [ "$had_prior" = 1 ]; then
    # Move the actual entry to a private name, not merely a stale copy.
    # Validate after displacement, including type, inode and contents.
    if ! sudo mv -T -- "$rules" "$backup/publication-prior" ||
       sudo test -L "$backup/publication-prior" ||
       ! sudo test -f "$backup/publication-prior" ||
       ! current_identity=$(sudo stat -c '%d:%i:%f:%u:%g:%s:%y' -- "$backup/publication-prior") ||
       [ "$current_identity" != "$prior_identity" ] ||
       ! sudo cmp -s -- "$backup/prior" "$backup/publication-prior"; then
      nvdriver_restore_unpublished
      return 1
    fi
  fi
  # link(2) fails if any entry appeared at the live name, including a mask.
  # Retain next as an inode witness until commit or completed rollback.
  if ! sudo ln -P -T -- "$backup/next" "$rules"; then
    nvdriver_restore_unpublished
    return 1
  fi
  NVDRIVER_UDEV_PUBLISHED=1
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

# Kernel module parameters are processed in order: the last assignment wins.
# Normalize a matching pair of double quotes without evaluating shell syntax.
nvdriver_effective_pci_target() {
  local arg target="*"
  for arg in "$@"; do
    case "$arg" in
      pci_target=*|pci-target=*) target=${arg#*=} ;;
    esac
  done
  if [[ "$target" == \"*\" ]]; then
    target=${target#\"}
    target=${target%\"}
  fi
  printf '%s' "$target"
}

# nvdriver registers its PCI driver as "nvidia" when that bus name is free and
# as "nvidia_rs" otherwise (kernel-open/nvidia/pci_driver.c). A directory is
# nvdriver's only when its "module" link names nvidia_rs; a coexisting stock
# nvidia GPU keeps its own driver directory behind the same "nvidia" name.
nvdriver_pci_driver_owned() {
  local target
  [ -d "$1" ] && target=$(readlink -- "$1/module" 2>/dev/null) || return 1
  case "$target" in
    */module/nvidia_rs) return 0 ;;
  esac
  return 1
}

nvdriver_pci_driver_dir() {
  local dir
  for dir in /sys/bus/pci/drivers/nvidia_rs /sys/bus/pci/drivers/nvidia; do
    if nvdriver_pci_driver_owned "$dir"; then
      printf '%s\n' "$dir"
      return 0
    fi
  done
  return 1
}

# Pin the driver directory through an open descriptor and re-check ownership
# through that descriptor. Unregistering nvdriver removes this kernfs
# directory, so a stock nvidia driver registering the same name later is a
# different directory: writes through /proc/$$/fd/<fd>/<attr> fail once nvdriver
# is gone instead of reaching the replacement driver's bind/unbind file.
nvdriver_pci_driver_pin() {
  local dir="$1" fd target
  exec {fd}<"$dir" || return 1
  target=$(readlink -- "/proc/$$/fd/$fd/module" 2>/dev/null) || target=
  case "$target" in
    */module/nvidia_rs)
      NVDRIVER_PCI_FD=$fd
      return 0 ;;
  esac
  exec {fd}<&-
  return 1
}

nvdriver_pci_unpin() {
  local fd=${NVDRIVER_PCI_FD:-}
  NVDRIVER_PCI_FD=
  [ -z "$fd" ] || exec {fd}<&-
}

# Read-only ownership check, not a transfer of PCI ownership.
nvdriver_verify_target() {
  local pci_root="$1" bdf="$2" driver
  [[ "$bdf" =~ ^[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-1][0-9a-fA-F]\.[0-7]$ ]] || return 1
  bdf=$(printf %s "$bdf" | tr A-F a-f)
  driver=$(readlink -f -- "$pci_root/devices/$bdf/driver") || return 1
  nvdriver_pci_driver_owned "$driver"
}
