#!/bin/bash
# Build, sign (when Secure Boot needs it), install and reload nvdriver
# (standalone nvidia_rs.ko + nvidia_rs_modeset.ko + nvidia_rs_drm.ko, plus
# optional UVM/modeset bridge modules).
#
# Order matters: build first, so a build failure leaves the running driver
# untouched; unload only once there is something to install; never report
# success while the old modules are still loaded.
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"

# The privileged steps below all call sudo, also when this runs as root.
if ! command -v sudo >/dev/null 2>&1; then
  echo "ERROR: install.sh needs sudo, also when run as root. Install the sudo package first." >&2
  exit 2
fi

# shellcheck source=tools/install_host_helpers.sh
if ! source tools/install_host_helpers.sh 2>/dev/null; then
  echo "ABORT: tools/install_host_helpers.sh is required for policy, ownership and PCI-binding verification." >&2
  exit 2
fi

RUNNING_KREL=$(uname -r)
KREL=${KREL:-$RUNNING_KREL}
if [[ "$KREL" != "$RUNNING_KREL" ]]; then
  printf 'KREL=%s does not match running kernel %s. Use make modules_install with KERNEL_UNAME and INSTALL_MOD_PATH to stage for another kernel.\n' "$KREL" "$RUNNING_KREL" >&2
  exit 2
fi
SIGN_FILE=/lib/modules/$KREL/build/scripts/sign-file
MOK_PRIV=${MOK_PRIV:-/var/lib/shim-signed/mok/MOK.priv}
MOK_DER=${MOK_DER:-/var/lib/shim-signed/mok/MOK.der}
INSTALL_DIR=/lib/modules/$KREL/updates/nvdriver
STANDALONE_DESKTOP=${STANDALONE_DESKTOP:-1}
# On hosts where every NVIDIA GPU is a headless 3D controller (PCI class 0x030200,
# e.g. Tesla V100 SXM2/PCIe) with no VGA/display controller (0x030000), default
# LOAD_DESKTOP_KMS=0 unless explicitly overridden so Wayland compositors running
# on an iGPU do not bind libEGL_nvidia to a headless compute card (#994).
if [ -z "${LOAD_DESKTOP_KMS+x}" ]; then
  LOAD_DESKTOP_KMS="$STANDALONE_DESKTOP"
  if [ "$LOAD_DESKTOP_KMS" = "1" ]; then
    nv_gpu_count=0
    nv_vga_count=0
    for d in /sys/bus/pci/devices/*; do
      [ -r "$d/vendor" ] && [ -r "$d/class" ] || continue
      if [ "$(cat "$d/vendor" 2>/dev/null)" = "0x10de" ]; then
        cls="$(cat "$d/class" 2>/dev/null)"
        case "$cls" in
          0x0300*) nv_gpu_count=$((nv_gpu_count + 1)); nv_vga_count=$((nv_vga_count + 1)) ;;
          0x0302*) nv_gpu_count=$((nv_gpu_count + 1)) ;;
        esac
      fi
    done
    if [ "$nv_gpu_count" -gt 0 ] && [ "$nv_vga_count" -eq 0 ]; then
      LOAD_DESKTOP_KMS=0
      echo "note: detected $nv_gpu_count headless NVIDIA 3D controller(s) and no NVIDIA display controller; defaulting LOAD_DESKTOP_KMS=0 (pass LOAD_DESKTOP_KMS=1 to override)"
    fi
  fi
fi
BUILD_BRIDGES=${BUILD_BRIDGES:-1}
BIND_DEV_NODES=${BIND_DEV_NODES:-1}
# Reads `/etc/default/nvdriver-tune` using the same grammar as `nvdriver-tune` CLI and systemd
# `EnvironmentFile`: whole-line `#`/`;` comments only, optional matching quotes, last assignment wins.
# Returns 0 if the saved policy explicitly disables auto-tuning, 1 otherwise.
saved_auto_tune_disabled() {
  local file=/etc/default/nvdriver-tune
  [ -f "$file" ] || return 1
  local line key val disabled=1
  while IFS= read -r line || [ -n "$line" ]; do
    line=${line#"${line%%[![:space:]]*}"}
    line=${line%"${line##*[![:space:]]}"}
    case "$line" in
      ''|'#'*|';'*) continue ;;
    esac
    case "$line" in
      *=*)
        key=${line%%=*}
        val=${line#*=}
        key=${key%"${key##*[![:space:]]}"}
        val=${val#"${val%%[![:space:]]*}"}
        if [ "$key" = "NVDRIVER_AUTO_TUNE" ]; then
          case "$val" in
            \"*\") val=${val#\"}; val=${val%\"} ;;
            \'*\') val=${val#\'}; val=${val%\'} ;;
          esac
          case "$val" in
            0|false|FALSE|no|NO) disabled=0 ;;
            *) disabled=1 ;;
          esac
        fi
        ;;
    esac
  done < "$file"
  return "$disabled"
}

_trim_ws() {
  local s=$1
  s=${s#"${s%%[![:space:]]*}"}
  s=${s%"${s##*[![:space:]]}"}
  printf '%s' "$s"
}

CONFIGURE_MODPROBE=${CONFIGURE_MODPROBE:-1}
CONFIGURE_UDEV=${CONFIGURE_UDEV:-1}
PUBLISH_CHAR_ALIASES=${PUBLISH_CHAR_ALIASES:-$(nvdriver_default_char_aliases "$BIND_DEV_NODES" "$CONFIGURE_MODPROBE")}
AUTO_TUNE_EXPLICIT=0
_auto_tune_env=$(_trim_ws "${AUTO_TUNE:-}")
_nvdriver_auto_tune_env=$(_trim_ws "${NVDRIVER_AUTO_TUNE:-}")
if [ -n "$_auto_tune_env" ]; then
  AUTO_TUNE_EXPLICIT=1
  AUTO_TUNE=$_auto_tune_env
elif [ -n "$_nvdriver_auto_tune_env" ]; then
  AUTO_TUNE_EXPLICIT=1
  case "$_nvdriver_auto_tune_env" in
    \"*\") _nvdriver_auto_tune_env=${_nvdriver_auto_tune_env#\"}; _nvdriver_auto_tune_env=${_nvdriver_auto_tune_env%\"} ;;
    \'*\') _nvdriver_auto_tune_env=${_nvdriver_auto_tune_env#\'}; _nvdriver_auto_tune_env=${_nvdriver_auto_tune_env%\'} ;;
  esac
  case "$_nvdriver_auto_tune_env" in
    0|false|FALSE|no|NO) AUTO_TUNE=0 ;;
    *) AUTO_TUNE=1 ;;
  esac
elif saved_auto_tune_disabled; then
  # Preserve an existing operator opt-out across plain reinstalls unless overridden explicitly.
  AUTO_TUNE=0
else
  AUTO_TUNE=1
fi
# Autoloading at boot and the stock blacklist come as one package, and it is opt-in.
# AUTOLOAD=0 (default) writes module options only: the stock driver keeps loading at
# boot, so a reboot after a failed bring-up comes back with a working desktop instead
# of nvidia_rs_drm with fbdev=0 (no console, no framebuffer) while the blacklist keeps
# stock out and there is no way to see why. AUTOLOAD=1 is for a machine that runs
# nvidia_rs as its only display driver: blacklist stock, point char-major-195-* at
# nvidia_rs, and autoload the modules from modules-load.d.
AUTOLOAD=${AUTOLOAD:-0}
# Keep stock NVIDIA modules loaded by default when the user opted into side-by-side mode
# (BIND_DEV_NODES=0 CONFIGURE_MODPROBE=0) so another GPU retains its stock driver.
if [ -z "${UNLOAD_STOCK+x}" ]; then
  if [ "$BIND_DEV_NODES" = "0" ] && [ "$CONFIGURE_MODPROBE" = "0" ]; then
    UNLOAD_STOCK=0
  else
    UNLOAD_STOCK=1
  fi
fi
EXTRACT_FIRMWARE=${EXTRACT_FIRMWARE:-1}
MODPROBE_ARGS=${MODPROBE_ARGS:-"runtime_engines=1 pci_target=*"}
# Only standalone installs reserve the stock UVM sysfs name. A supplied
# uvm_sysfs_compat option in MODPROBE_ARGS can override the default.
if [ "$CONFIGURE_MODPROBE" = "1" ] && [ "$BIND_DEV_NODES" = "1" ] && [ "$UNLOAD_STOCK" = "1" ]; then
  MODPROBE_ARGS="uvm_sysfs_compat=1 $MODPROBE_ARGS"
fi
nvdriver_parse_modprobe_args "$MODPROBE_ARGS"
INSTALL_VOLTA_FOREVER=${INSTALL_VOLTA_FOREVER:-auto}
SKIP_VOLTA_FOREVER=${SKIP_VOLTA_FOREVER:-0}
VOLTA_FOREVER_VERSION=${VOLTA_FOREVER_VERSION:-0.1.6}
VOLTA_FOREVER_DEFAULT_VERSION=0.1.6
VOLTA_FOREVER_DEFAULT_INSTALLER_SHA256=c71507aada55892087bce2df05621533ba9edf60cd805ac12bc0e6f55c5b52e1

sb_enabled() { mokutil --sb-state 2>/dev/null | grep -q 'SecureBoot enabled'; }
# mokutil exits non-zero when the key IS enrolled; under pipefail a plain pipeline would read as "not enrolled"
mok_enrolled() { local out; out=$(mokutil --test-key "$MOK_DER" 2>/dev/null || true); grep -q 'is already enrolled' <<<"$out"; }

has_volta_gpu() {
  local dev vendor id
  for dev in /sys/bus/pci/devices/*; do
    [ -r "$dev/vendor" ] && [ -r "$dev/device" ] || continue
    vendor=$(<"$dev/vendor")
    [ "$vendor" = "0x10de" ] || continue
    id=$(<"$dev/device")
    case "${id,,}" in
      0x1d81|0x1db1|0x1db2|0x1db3|0x1db4|0x1db5|0x1db6|0x1db7|0x1db8|0x1dba|0x1df0|0x1df2|0x1df5|0x1df6)
        return 0
        ;;
    esac
  done
  return 1
}

install_volta_forever() {
  if [ "$SKIP_VOLTA_FOREVER" = "1" ] || [ "$INSTALL_VOLTA_FOREVER" = "0" ]; then
    return 0
  fi
  if [ "$INSTALL_VOLTA_FOREVER" = "auto" ]; then
    if ! has_volta_gpu; then
      return 0
    fi
  elif [ "$INSTALL_VOLTA_FOREVER" != "1" ]; then
    echo "WARN: unknown INSTALL_VOLTA_FOREVER=$INSTALL_VOLTA_FOREVER (expected auto, 1, or 0); skipping volta-forever." >&2
    return 0
  fi

  local vf_prefix vf_bin vf_url vf_script expected_sha got_sha
  if [ "$(id -u)" = "0" ]; then
    vf_prefix=${VF_PREFIX:-/opt/volta-forever}
    vf_bin=${VF_BIN:-/usr/local/bin}
  else
    vf_prefix=${VF_PREFIX:-${XDG_DATA_HOME:-$HOME/.local/share}/volta-forever}
    vf_bin=${VF_BIN:-$HOME/.local/bin}
  fi

  if [ -x "$vf_bin/vf" ] && [ -f "$vf_prefix/volta-forever-$VOLTA_FOREVER_VERSION-linux-x86_64/VERSION" ]; then
    echo "== volta-forever =="
    echo "volta-forever v$VOLTA_FOREVER_VERSION already installed at $vf_bin/vf (set SKIP_VOLTA_FOREVER=1 to skip)."
    return 0
  fi

  echo "== volta-forever (CUDA 13 compatibility for Volta / V100) =="
  echo "Volta GPU detected; installing pinned volta-forever v$VOLTA_FOREVER_VERSION (set SKIP_VOLTA_FOREVER=1 to opt out)."
  vf_url="https://raw.githubusercontent.com/nbald/volta-forever/v${VOLTA_FOREVER_VERSION}/install.sh"
  vf_script=$(mktemp "${TMPDIR:-/tmp}/nvdriver-vf-install.XXXXXX")

  if command -v curl >/dev/null 2>&1; then
    if ! curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$vf_script" "$vf_url"; then
      rm -f "$vf_script"
      echo "WARN: failed to download volta-forever installer ($vf_url); skipping (nvdriver itself is installed)." >&2
      return 0
    fi
  elif command -v wget >/dev/null 2>&1; then
    if ! wget -q --https-only -O "$vf_script" "$vf_url"; then
      rm -f "$vf_script"
      echo "WARN: failed to download volta-forever installer ($vf_url); skipping (nvdriver itself is installed)." >&2
      return 0
    fi
  else
    rm -f "$vf_script"
    echo "WARN: neither curl nor wget found; skipping volta-forever install." >&2
    return 0
  fi

  expected_sha=${VOLTA_FOREVER_INSTALLER_SHA256:-}
  if [ -z "$expected_sha" ] && [ "$VOLTA_FOREVER_VERSION" = "$VOLTA_FOREVER_DEFAULT_VERSION" ]; then
    expected_sha=$VOLTA_FOREVER_DEFAULT_INSTALLER_SHA256
  fi
  if [ -n "$expected_sha" ]; then
    got_sha=$(sha256sum "$vf_script" | awk '{print $1}')
    if [ "$got_sha" != "$expected_sha" ]; then
      rm -f "$vf_script"
      echo "WARN: volta-forever installer SHA-256 mismatch (got $got_sha, expected $expected_sha); refusing to run it." >&2
      return 0
    fi
  fi

  if ! VF_VERSION="$VOLTA_FOREVER_VERSION" sh "$vf_script"; then
    echo "WARN: volta-forever install did not complete; nvdriver itself is installed and verified." >&2
  fi
  rm -f "$vf_script"
}

echo "== build =="
make modules
KO_FILES=(kernel-open/nvidia_rs.ko)
HAS_MODESET_KO=0
HAS_DRM_KO=0
for opt_ko in kernel-open/nvidia_rs_modeset.ko kernel-open/nvidia_rs_drm.ko kernel-open/nvidia_rs_peermem.ko; do
  if [ -f "$opt_ko" ]; then
    KO_FILES+=("$opt_ko")
  fi
done
if [ -f kernel-open/nvidia_rs_modeset.ko ]; then HAS_MODESET_KO=1; fi
if [ -f kernel-open/nvidia_rs_drm.ko ]; then HAS_DRM_KO=1; fi
if [ "$BUILD_BRIDGES" = "1" ]; then
  make uvm-bridge
  make modeset-bridge
  KO_FILES+=(
    kernel-open/uvm_bridge/nvidia_rs_uvm_bridge.ko
    kernel-open/modeset_bridge/nvidia_rs_modeset_bridge.ko
  )
fi
HAS_NVDRIVER_TUNE_BIN=0
if [ "$AUTO_TUNE" = "1" ] && [ -f src/tools/nvdriver-tune/Cargo.toml ] && command -v cargo >/dev/null 2>&1; then
  echo "== build nvdriver-tune =="
  cargo build --release --manifest-path src/tools/nvdriver-tune/Cargo.toml
  if [ -x target/release/nvdriver-tune ]; then
    HAS_NVDRIVER_TUNE_BIN=1
  fi
fi

if sb_enabled; then
  echo "== Secure Boot is enabled: signing =="
  if [ ! -r "$MOK_PRIV" ] && ! sudo test -r "$MOK_PRIV"; then
    echo "ABORT: Secure Boot is on and no MOK private key at $MOK_PRIV." >&2
    echo "       Unsigned modules will not load; the box would come up GPU-less." >&2
    echo "       Create one (e.g. 'sudo update-secureboot-policy --new-key') or set MOK_PRIV/MOK_DER." >&2
    exit 1
  fi
  if ! mok_enrolled; then
    echo "ABORT: $MOK_DER is not enrolled in the firmware; signed modules would still be rejected." >&2
    echo "       Run: sudo mokutil --import $MOK_DER ; reboot ; 'Enroll MOK' in MokManager. Then rerun." >&2
    exit 1
  fi
  for ko in "${KO_FILES[@]}"; do
    sudo "$SIGN_FILE" sha256 "$MOK_PRIV" "$MOK_DER" "$ko"
    modinfo -F signer "$ko" | grep -q . || { echo "ABORT: signing $ko failed" >&2; exit 1; }
  done
fi

if [ "$EXTRACT_FIRMWARE" = "1" ]; then
  source tools/stage_ad102_firmware.sh
  stage_ad102_firmware /sys/bus/pci/devices /usr/src /lib/firmware "$MODPROBE_ARGS"
fi

# Two installs that select opposite AUTOLOAD modes must not interleave their
# policy writes: trial mode removes /etc/modules-load.d/nvdriver.conf, so a
# concurrent opt-in install could leave the stock blacklist in place with
# nothing to autoload at boot. The lock is taken before the unload phase, not
# around the configuration writes: refusing a stale lock after the display
# driver was already stopped and the module files replaced would leave the
# machine without the driver it booted with. It is released before the reload,
# so the wait never covers the current-boot driver state.
POLICY_LOCK=${NVDRIVER_POLICY_LOCK:-/run/lock/nvdriver-policy.lock}
POLICY_LOCK_HELD=0
release_policy_lock() {
  if [ "$POLICY_LOCK_HELD" = "1" ]; then
    POLICY_LOCK_HELD=0
    sudo rm -rf -- "$POLICY_LOCK" 2>/dev/null || true
  fi
}
acquire_policy_lock() {
  local tries=${NVDRIVER_POLICY_LOCK_TRIES:-60}
  # /run/lock is not guaranteed to exist (minimal images, hosts without systemd), and a
  # missing parent would turn every acquire into a full wait that ends in the ERROR path.
  # Use mkdir -p so existing parent directory permissions (e.g. /run/lock) are preserved.
  sudo mkdir -p -- "$(dirname -- "$POLICY_LOCK")" 2>/dev/null || true
  while ! sudo mkdir -- "$POLICY_LOCK" 2>/dev/null; do
    tries=$((tries - 1))
    if [ "$tries" -le 0 ]; then
      echo "ERROR: cannot create $POLICY_LOCK; another install may hold it - remove the directory once no install is running." >&2
      exit 3
    fi
    sleep 1
  done
  POLICY_LOCK_HELD=1
  # Keep a still-armed optional-pack cleanup (clear_staged_pack, below) when this replaces
  # its EXIT trap after a failed cleanup.
  trap 'if declare -F clear_staged_pack >/dev/null && [ -n "${staged_dir:-}" ]; then clear_staged_pack || true; fi; release_policy_lock' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
}
if [ "$CONFIGURE_MODPROBE" = "1" ] || [ "$CONFIGURE_UDEV" = "1" ] || [ "$BIND_DEV_NODES" = "1" ] ||
   [ "$AUTO_TUNE" = "1" ] || [ "$AUTO_TUNE_EXPLICIT" = "1" ] || [ -e /etc/systemd/system/nvdriver-devnodes.service ] ||
   [ -e /etc/systemd/system/nvdriver-tune.service ] || [ -e /etc/default/nvdriver-tune ]; then
  # The binder reconcile below writes systemd state even when every configuration
  # switch is off, so an existing unit puts that run in the same lock domain as an
  # install that enables it: without the lock an all-off rerun could disable the
  # unit right after a concurrent opt-in install enabled it.
  acquire_policy_lock
fi

# Serialize cooperating installers through all policy and teardown steps.
if [ "$CONFIGURE_UDEV" = "1" ]; then
  nvdriver_lock_udev /etc/udev/rules.d
fi
nvdriver_guard_live_persistence "$UNLOAD_STOCK" /sys/module

# Restore a retained prior udev policy before node recovery, snapshot cleanup
# or a persistenced restart handoff. A failed reload keeps the policy backup
# along with the device-node snapshot and restart obligation for a retry.
rollback_pending_udev_policy() {
  [ -n "${NVDRIVER_UDEV_BACKUP:-}" ] || return 0
  if ! nvdriver_finish_udev rollback; then
    echo "WARN: policy rollback incomplete; preserving device-node recovery state and nvidia-persistenced restart obligation for a retry" >&2
    return 1
  fi
}
# In coexistence mode, require permission-only rules before teardown. The
# later legacy configuration block must not repeat this adoption step.
if [ "$CONFIGURE_UDEV" = "1" ] && [ "$PUBLISH_CHAR_ALIASES" = "0" ]; then
  trap 'rc=$?; if [ -n "${NVDRIVER_UDEV_BACKUP:-}" ]; then nvdriver_finish_udev rollback || echo "WARN: policy rollback incomplete" >&2; fi; release_policy_lock; exit "$rc"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  nvdriver_configure_udev 0 /etc/udev/rules.d/70-nvdriver.rules retain
fi

echo "== unload =="
node_policy_state_dir=${NVDRIVER_NODE_POLICY_STATE_DIR:-/run/nvdriver/device-node-policy}
node_policy_state_dir=${node_policy_state_dir%/}
persistenced_restart_dir=${node_policy_state_dir%/*}/persistenced-restart
node_policy_state_loaded=0
node_policy_state_saved=0
node_policy_state_staged=0
node_policy_recovery_pending=0
node_policy_recovered_binding=0
node_policy_rollback_verified=0
node_policy_teardown_started=0
node_policy_commit=0
node_policy_loaded_acl_names=()
clear_node_policy_snapshot() {
  if [ "$node_policy_state_saved" = 1 ] || [ "$node_policy_state_loaded" = 1 ] ||
     [ "$node_policy_state_staged" = 1 ]; then
    if ! sudo rm -rf -- "$node_policy_state_dir" 2>/dev/null; then
      echo "WARN: could not remove the device-node policy snapshot at $node_policy_state_dir." >&2
    fi
  fi
  node_policy_state_saved=0
  node_policy_state_loaded=0
  node_policy_state_staged=0
  node_policy_recovery_pending=0
  node_policy_recovered_binding=0
  node_policy_loaded_acl_names=()
  retained_recovery_bdfs=()
  retained_recovery_minors=()
  retained_recovery_alias_for_bdf=()
  retained_binding_minors=()
  retained_binding_identities=()
  retained_vf_counts=()
  retained_pending_minors=()
  retained_persistenced_restart=0
}
rollback_dir=$(mktemp -d) || exit 1
clear_rollback_images() {
  rm -rf -- "$rollback_dir"
  if [ "$node_policy_commit" = 1 ] ||
     [ "$node_policy_rollback_verified" = 1 ] ||
     { [ "$node_policy_teardown_started" != 1 ] &&
       [ "$node_policy_recovery_pending" != 1 ]; }; then
    clear_node_policy_snapshot
  fi
}
# The nvidia-persistenced restart obligation is independent of the rollback
# layout: the old-layout snapshot is retired once rollback is verified or the
# old modules are unloaded, while an owed restart survives both until systemd
# confirms the start. The directory itself is the record; removing it cancels
# the obligation explicitly.
load_persistenced_restart_obligation() {
  # Exit 3 means confirmed absence; any other check failure is an error.
  sudo sh -c 'if [ -e "$1" ]; then exit 0; else exit 3; fi' _ "$persistenced_restart_dir" 2>/dev/null; rc=$?
  if [ "$rc" = 3 ]; then
    return 0
  elif [ "$rc" != 0 ]; then
    echo "ABORT: could not inspect the nvidia-persistenced restart obligation at $persistenced_restart_dir." >&2
    return 1
  fi
  if ! sudo test -d "$persistenced_restart_dir"; then
    echo "ABORT: the nvidia-persistenced restart obligation at $persistenced_restart_dir is not a directory; preserve or remove it before retrying." >&2
    return 1
  fi
  persistenced_restart_owed=1
}
record_persistenced_restart_obligation() {
  [ "$persistenced_restart_owed" = 1 ] || return 0
  if ! sudo install -d -m 0700 -- "$persistenced_restart_dir"; then
    echo "ABORT: could not record the nvidia-persistenced restart obligation at $persistenced_restart_dir." >&2
    return 1
  fi
}
clear_persistenced_restart_obligation() {
  if sudo test -e "$persistenced_restart_dir"; then
    if ! sudo rm -rf -- "$persistenced_restart_dir" 2>/dev/null; then
      echo "WARN: could not remove the nvidia-persistenced restart obligation at $persistenced_restart_dir." >&2
      return 1
    fi
    if sudo test -e "$persistenced_restart_dir"; then
      echo "WARN: could not remove the nvidia-persistenced restart obligation at $persistenced_restart_dir." >&2
      return 1
    fi
  fi
  persistenced_restart_owed=0
}
# A recovered GPU binding recreates its device nodes with the driver's
# creation policy. Any exit after that bind must leave every node still
# differing from its retained policy locked to mode 0000, independently of
# rollback, so a failure never leaves it wider than the snapshot recorded.
# The tag removal must sort after the managed 70-nvdriver.rules and before
# systemd's 73-seat-late.rules: that seat rule queues the uaccess builtin
# while the tag is still present, and the queued builtin later applies the
# active-seat ACL without rechecking the tag. The 99 rule retains the late
# MODE="0000" restriction after every other rule.
recovery_lock_tag_rule() {
  printf '/run/udev/rules.d/71-nvdriver-recovery-lock.rules\n'
}
recovery_lock_rule() {
  printf '/run/udev/rules.d/99-nvdriver-recovery-lock.rules\n'
}
# The lock rule is only half of the emergency restriction: udev keeps applying
# its in-memory ruleset until a reload lands. A marker under the retained
# node-policy state records that the lock was installed, so a retry that finds
# the rule unlinked but the marker left still re-runs the reload instead of
# admitting the new driver while udev may keep the old ruleset loaded.
# The marker lives outside the node-policy snapshot directory: snapshot cleanup
# runs before the rule removal on the module-removal path, and the marker must
# survive until the removal reload is confirmed or a retry cannot tell an
# unconfirmed cleanup from no lock at all.
recovery_lock_marker() {
  printf '/run/nvdriver/recovery-lock-installed\n'
}
withhold_node_widening_udev_rule() {
  local rule tag_rule marker path bdf name drm_bdf entry minor live dev dev_link line retained_rule rule_path
  local -A seen=()
  local -A seen_line=()
  local -A seen_tag_line=()
  local -a lines=() retained_lines=() tag_lines=()
  rule=$(recovery_lock_rule)
  tag_rule=$(recovery_lock_tag_rule)
  marker=$(recovery_lock_marker)
  # A recovery rule left by an earlier run still protects the nodes it names
  # until recovery is verified. Keep its lines and treat the GPUs it covers as
  # inherited recovered bindings, so a narrower retry that issues no new bind
  # does not replace the rule with its own smaller set or skip relocking those
  # GPUs' nodes.
  for rule_path in "$tag_rule" "$rule"; do
    [ -e "$rule_path" ] || continue
    if ! retained_rule=$(cat -- "$rule_path" 2>/dev/null); then
      echo "WARNING: could not read the retained temporary recovery udev rule." >&2
      return 1
    fi
    while IFS= read -r line; do
      case "$line" in
        ''|'#'*) continue ;;
      esac
      if [ -z "${seen_line[$line]:-}" ]; then
        retained_lines+=("$line")
        seen_line[$line]=1
      fi
    done <<< "$retained_rule"
  done
  for path in "${!saved_node_policies[@]}"; do
    bdf=${saved_node_pci_bdfs[$path]:-}
    name=${path##*/}
    for line in "${retained_lines[@]}"; do
      case "$line" in
        *"KERNEL==\"$name\""*) ;;
        *) continue ;;
      esac
      if [ -n "$bdf" ]; then
        case "$line" in
          *DEVPATH==*)
            case "$line" in
              *"DEVPATH==\"*/$bdf/*\""*) ;;
              *) continue ;;
            esac ;;
        esac
        recovered_node_policy_bdfs[$bdf]=1
      fi
      break
    done
  done
  for path in "${!saved_node_policies[@]}"; do
    bdf=${saved_node_pci_bdfs[$path]:-}
    name=${path##*/}
    if [ -n "$bdf" ]; then
      [ -n "${recovered_node_policy_bdfs[$bdf]:-}" ] || continue
    fi
    drm_bdf=${saved_node_drm_bdfs[$path]:-}
    # A DRM pathname can be reused by another GPU while its saved PCI device
    # keeps its identity: only name nodes still associated with the device
    # they were captured from (the same check node_policy_relock applies).
    # Before the recovery bind recreates the node, its path is still absent;
    # keep the PCI-scoped rule so the node cannot be widened at creation.
    if [ -n "$drm_bdf" ] && { [ -e "$path" ] || [ -L "$path" ]; } &&
       ! node_policy_drm_matches "$path" "$drm_bdf"; then
      continue
    fi
    if ! node_policy_pci_matches "$path"; then
      continue
    fi
    # A shared node has no PCI BDF and therefore no safe PCI-scoped match.
    # Rollback can still recreate it by reloading its module, so cover every
    # saved nvdriver shared node by exact kernel name in the driver's own
    # subsystems; queued add events run after the installed widening rule and
    # must not restore a wider mode. Per-GPU and DRM nodes require their saved
    # PCI scope and are left to the checks above when no BDF was recorded.
    if [ -z "$bdf" ]; then
      case "$path" in
        /dev/dri/*|/dev/nvidia[0-9]*|/dev/nvidia-rs-rmapi-gpu[0-9]*)
          continue ;;
      esac
      case "$name" in
        nvidia-rs*)
          entry="$name|"
          [ -n "${seen[$entry]:-}" ] && continue
          seen[$entry]=1
          lines+=("SUBSYSTEM==\"misc\", KERNEL==\"$name\", MODE=\"0000\"")
          lines+=("SUBSYSTEM==\"nvidia-rs-compat\", KERNEL==\"$name\", MODE=\"0000\"")
          ;;
      esac
      continue
    fi
    # The GPU minor owner must still be the saved device for the minor-based
    # alias names.
    case "$name" in
      nvidia-rs-rmapi-gpu[0-9]*)
        minor=${name#nvidia-rs-rmapi-gpu}
        live=
        for dev in /sys/bus/pci/drivers/nvidia_rs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*; do
          [ -e "$dev" ] || continue
          if [ "$(registered_minor "${dev##*/}" 2>/dev/null || true)" = "$minor" ]; then
            live=$dev
            break
          fi
        done
        if [ -n "$live" ] && [ "${live##*/}" != "$bdf" ]; then
          continue
        fi ;;
      nvidia[0-9]*)
        if [ "$(registered_minor "$bdf" 2>/dev/null || true)" != "${name#nvidia}" ]; then
          continue
        fi ;;
    esac
    entry="$name|$bdf"
    [ -n "${seen[$entry]:-}" ] && continue
    seen[$entry]=1
    # Scope every line to the saved PCI device as well as the kernel name, so
    # pathname reuse cannot restrict another GPU's node: DRM nodes match on
    # the BDF in their devpath; misc nodes scope by the PCI ancestor symlink
    # when one exists. Native /dev/nvidiaN GPU nodes are created in the
    # nvidia-rs-compat subsystem, not misc, so they scope directly by the
    # saved PCI binding instead of a /sys/class/misc ancestor. The per-GPU
    # RMAPI miscdevice is virtual (no PCI parent), so it can only be matched
    # by name; its association is checked above before the name is taken.
    case "$path" in
      /dev/dri/*)
        lines+=("SUBSYSTEM==\"drm\", KERNEL==\"$name\", DEVPATH==\"*/$bdf/*\", MODE=\"0000\", TAG-=\"uaccess\"") ;;
      /dev/nvidia[0-9]*)
        lines+=("SUBSYSTEM==\"nvidia-rs-compat\", KERNEL==\"$name\", DEVPATH==\"*/$bdf/*\", MODE=\"0000\"") ;;
      *)
        dev_link=
        if [ -e "/sys/class/misc/$name/device" ]; then
          dev_link=$(readlink -f "/sys/class/misc/$name/device" 2>/dev/null || true)
        fi
        if [ -n "$dev_link" ] && [ "${dev_link##*/}" = "$bdf" ]; then
          lines+=("SUBSYSTEM==\"misc\", KERNEL==\"$name\", DEVPATH==\"*/$bdf/*\", MODE=\"0000\"")
        else
          lines+=("SUBSYSTEM==\"misc\", KERNEL==\"$name\", MODE=\"0000\"")
        fi ;;
    esac
  done
  for line in "${retained_lines[@]}" "${lines[@]}"; do
    case "$line" in
      *'TAG-="uaccess"'*) ;;
      *) continue ;;
    esac
    case "$line" in
      *'DEVPATH=="*/'*) ;;
      *) continue ;;
    esac
    if [ -z "${seen_tag_line[$line]:-}" ]; then
      seen_tag_line[$line]=1
      tag_lines+=("$line")
    fi
  done
  if [ "${#lines[@]}" -eq 0 ] && [ "${#tag_lines[@]}" -eq 0 ]; then
    return 0
  fi
  # Record the recovery marker first, so a loaded lock rule can never exist
  # without its marker (a failed reload below still leaves the marker for a
  # retry). The marker lives outside the snapshot directory.
  if ! sudo install -d -m 0700 -- "$(dirname -- "$marker")" ||
     ! sudo install -m 0600 /dev/null "$marker"; then
    echo "WARNING: could not record the temporary recovery rule installation." >&2
    return 1
  fi
  # Explicit temporary authority, limited to the device nodes of GPUs rebound
  # by this recovery invocation and scoped to their saved PCI device, removed
  # after verified recovery and never kept across reboot (/run).
  if ! sudo mkdir -p /run/udev/rules.d; then
    echo "WARNING: could not create the temporary recovery udev rule directory." >&2
    sudo rm -f -- "$marker" 2>/dev/null || true
    return 1
  fi
  local tmp
  if [ "${#tag_lines[@]}" -gt 0 ]; then
    tmp=$(mktemp) || return 1
    {
      printf '# nvdriver emergency recovery tag lock (temporary; removed after verified recovery)\n'
      for line in "${tag_lines[@]}"; do
        printf '%s\n' "$line"
      done
    } > "$tmp"
    if ! sudo install -m 0644 "$tmp" "$tag_rule"; then
      rm -f "$tmp"
      echo "WARNING: could not write the temporary recovery tag udev rule." >&2
      return 1
    fi
    rm -f "$tmp"
  fi
  tmp=$(mktemp) || return 1
  {
    printf '# nvdriver emergency recovery lock (temporary; removed after verified recovery)\n'
    for line in "${retained_lines[@]}"; do
      printf '%s\n' "$line"
    done
    for line in "${lines[@]}"; do
      [ -n "${seen_line[$line]:-}" ] && continue
      seen_line[$line]=1
      printf '%s\n' "$line"
    done
  } > "$tmp"
  if ! sudo install -m 0644 "$tmp" "$rule"; then
    rm -f "$tmp"
    echo "WARNING: could not write the temporary recovery udev rule." >&2
    return 1
  fi
  rm -f "$tmp"
  if ! sudo udevadm control --reload-rules 2>/dev/null; then
    echo "WARNING: udev did not accept the temporary recovery rule; the device-node chmod still applies." >&2
    return 1
  fi
}
restore_node_widening_udev_rule() {
  local rule tag_rule marker marker_state=0 path
  rule=$(recovery_lock_rule)
  tag_rule=$(recovery_lock_tag_rule)
  marker=$(recovery_lock_marker)
  # Nothing was ever installed (or a confirmed cleanup already ran): there is
  # no in-memory ruleset to retire. The state directory is root-only, so the
  # marker is probed through sudo like the snapshot load. Only exit 1 is a
  # confirmed absence; a failed probe must stay failure rather than skip the
  # reload or the marker cleanup.
  sudo test -e "$marker" 2>/dev/null || marker_state=$?
  if [ ! -e "$rule" ] && [ ! -e "$tag_rule" ] && [ "$marker_state" -eq 1 ]; then
    return 0
  fi
  for path in "$tag_rule" "$rule"; do
    if [ -e "$path" ] && ! sudo rm -f "$path"; then
      echo "WARNING: could not remove the temporary recovery udev rule." >&2
      return 1
    fi
  done
  if ! sudo udevadm control --reload-rules; then
    echo "WARNING: udev did not accept removal of the temporary recovery rule; keep the recovery record for a retry." >&2
    return 1
  fi
  marker_state=0
  sudo test -e "$marker" 2>/dev/null || marker_state=$?
  case "$marker_state" in
    0)
      if ! sudo rm -f -- "$marker"; then
        echo "WARNING: could not clear the temporary recovery rule record." >&2
        return 1
      fi ;;
    1) ;;
    *)
      echo "WARNING: could not inspect the temporary recovery rule record; keep the recovery record for a retry." >&2
      return 1 ;;
  esac
}
restrict_recovered_node_policies() {
  local path ok=1
  [ "$node_policy_recovered_binding" = 1 ] || return 0
  # Any restriction path may race a queued add event (including an EXIT trap
  # before settle reports): withhold the managed widening rule first, drain
  # best-effort, then lock every saved node regardless of its current policy.
  withhold_node_widening_udev_rule || true
  settle_restored_node_udev >/dev/null 2>&1 || true
  for path in "${!saved_node_policies[@]}"; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    local bdf=${saved_node_pci_bdfs[$path]:-}
    if [ -n "$bdf" ] && [ -z "${recovered_node_policy_bdfs[$bdf]:-}" ]; then
      # This GPU was not recreated by a recovery bind: keep its verified policy.
      continue
    fi
    if ! node_policy_relock "$path"; then
      ok=0
    fi
  done
  [ "$ok" = 1 ]
}
udev_settle_failed=0
trap 'set +e; if rollback_pending_udev_policy; then ( set -e; restrict_recovered_node_policies || true; clear_rollback_images ); else restrict_recovered_node_policies || true; fi; release_policy_lock' EXIT
PERSISTENCED_WAS_ACTIVE=0
# A live GP107 runtime holds a module reference until its verified teardown.
bound=(/sys/bus/pci/drivers/nvidia_rs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*)
prepared=()
legacy_unbind_attempts=()
module_unload_attempts=()
stock_unload_attempts=()
stock_unload_images=()
alias_restore_attempts=()
declare -A retained_recovery_bdfs=()
declare -A retained_recovery_minors=()
declare -A retained_recovery_alias_for_bdf=()
declare -A retained_binding_minors=()
declare -A retained_binding_identities=()
declare -A retained_vf_counts=()
declare -A retained_pending_minors=()
retained_persistenced_restart=0
persistenced_restart_owed=0
declare -A alias_bdfs=()
declare -A native_bdfs=()
declare -A saved_drm_cards=()
declare -A saved_minors=()
declare -A saved_bindings=()
declare -A verified_bindings=()
declare -A saved_pci_identities=()
declare -A saved_vf_counts=()
declare -A stock_images=()
declare -A replacement_images=()
declare -A saved_module_args=()
declare -A saved_node_policies=()
declare -A saved_node_acl_states=()
declare -A saved_node_acl_files=()
declare -A saved_node_guards=()
declare -A saved_node_drm_bdfs=()
declare -A saved_node_pci_bdfs=()
declare -A saved_node_pci_identities=()
declare -A recovered_node_policy_bdfs=()
recovery_device_mode_original=
recovery_device_mode_changed=0
declare -A saved_alias_sources=()
declare -A saved_alias_bdfs=()
declare -A saved_alias_minors=()
declare -A saved_alias_pci_identities=()
node_policy_paths=()
node_policy_association_conflict=0
preparing=
core_removal_pending=0
registered_minor() {
  local bdf=${1##*/} minor
  if grep -Fq '(nvdriver clean-room Rust)' /proc/driver/nvidia/version 2>/dev/null &&
     minor=$(awk '/^Device Minor:[[:space:]]/ { print $3 }' "/proc/driver/nvidia/gpus/$bdf/information" 2>/dev/null) &&
     [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]]; then
    printf '%s\n' "$minor"
    return
  fi
  if [ -r /dev/nvidia-rs-rmapi-ctl ] && [ -w /dev/nvidia-rs-rmapi-ctl ]; then
    timeout -k 1 5 python3 tools/nvdriver_gpu_minor.py "$bdf"
  else
    timeout -k 1 5 sudo -- /usr/bin/python3 -I -B "$PWD/tools/nvdriver_gpu_minor.py" "$bdf"
  fi
}
next_gpu_minor() {
  local dev minor
  local -A occupied=()
  for dev in /sys/bus/pci/drivers/nvidia_rs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*; do
    [ -e "$dev" ] || continue
    minor=$(registered_minor "$dev" 2>/dev/null) || return 1
    [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]] || return 1
    occupied[$minor]=1
  done
  minor=0
  while [ -n "${occupied[$minor]:-}" ]; do
    minor=$((minor + 1))
  done
  printf '%s\n' "$minor"
}
is_native_gpu_node() {
  local name=$1 node=/dev/$1 hex_minor
  hex_minor=$(printf '%x' "${name#nvidia}")
  [ -c "$node" ] && [ "$(stat -Lc '%t:%T' "$node" 2>/dev/null)" = "c3:$hex_minor" ]
}
record_native_gpu_binding() {
  local bdf=$1 name=nvidia$2
  if is_native_gpu_node "$name"; then
    native_bdfs[$name]=$bdf
  fi
}
# The driver link identifies the binding. Its PCI device target can survive
# an unbind and rebind at the same address, so stat the link itself.
binding_identity() {
  stat -c '%d:%i' -- "$1"
}
binding_matches_snapshot() {
  local dev=$1 current_binding
  current_binding=$(binding_identity "$dev") || return 1
  [ "$current_binding" = "${saved_bindings[$dev]:-}" ]
}
# The binding rollback expects at an address: the identity verified when it
# rebound the device, or the snapshot identity while that binding is present.
expected_binding_identity() {
  local dev=$1
  if [ -n "${verified_bindings[$dev]:-}" ]; then
    printf '%s\n' "${verified_bindings[$dev]}"
  elif binding_matches_snapshot "$dev"; then
    printf '%s\n' "${saved_bindings[$dev]:-}"
  fi
}
binding_matches_identity() {
  local dev=$1 expected=$2 current_binding
  [ -n "$expected" ] || return 1
  current_binding=$(binding_identity "$dev") || return 1
  [ "$current_binding" = "$expected" ]
}
# The pin both the pre-teardown alias preflight and rollback hand to
# tools/bind_dev_nodes.sh for one saved GPU alias.
gpu_alias_pin_spec() {
  local alias=$1 bdf=${alias_bdfs[$1]:-} dev expected_binding
  [ -n "$bdf" ] && [ -n "${saved_pci_identities[$bdf]:-}" ] || return 1
  dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
  expected_binding=$(expected_binding_identity "$dev") || return 1
  binding_matches_identity "$dev" "$expected_binding" || return 1
  printf '%s=%s,%s,%s,%s\n' "$alias" "$bdf" "$expected_binding" \
    "${saved_pci_identities[$bdf]}" "${alias#nvidia}"
}
# The PCI attributes identify the device behind the driver link. Unlike the
# link inode they stay readable after an unbind, so rollback can tell the
# snapshotted device from a replacement at the same address.
pci_device_identity() {
  local dir=/sys/bus/pci/devices/$1
  local vendor device subsystem_vendor subsystem_device
  [ -r "$dir/vendor" ] && [ -r "$dir/device" ] &&
    [ -r "$dir/subsystem_vendor" ] && [ -r "$dir/subsystem_device" ] || return 1
  vendor=$(<"$dir/vendor") || return 1
  device=$(<"$dir/device") || return 1
  subsystem_vendor=$(<"$dir/subsystem_vendor") || return 1
  subsystem_device=$(<"$dir/subsystem_device") || return 1
  printf '%s:%s:%s:%s\n' "$vendor" "$device" "$subsystem_vendor" "$subsystem_device"
}
pci_device_matches_snapshot() {
  local identity
  identity=$(pci_device_identity "$1") || return 1
  [ "$identity" = "${saved_pci_identities[$1]:-}" ]
}
# The driver link, the PCI device behind it and the registered minor must all
# still match the snapshot before an address-based operation consumes the
# binding.
binding_layout_matches_snapshot() {
  local dev=$1 bdf=${1##*/} minor
  binding_matches_snapshot "$dev" || return 1
  pci_device_matches_snapshot "$bdf" || return 1
  minor=$(registered_minor "$bdf" 2>/dev/null) || return 1
  [ "$minor" = "${saved_minors[$dev]:-}" ] || return 1
  binding_matches_snapshot "$dev"
}
has_drm_card() {
  local card
  for card in "$1"/drm/card[0-9]*; do
    if [[ ${card##*/} =~ ^card[0-9]+$ ]] && [ -r "$card/dev" ]; then
      return 0
    fi
  done
  return 1
}
# The driver recreates its character devices on rebind with its creation
# policy (DeviceFile* and udev rules), not an administrator's later mode,
# ownership or ACL. Snapshot the effective policy of every GPU device node the
# rollback path can recreate or republish, and reproduce and verify it as soon
# as the node exists, before saved aliases are republished and before rollback
# reports the nodes ready or restarts nvidia-persistenced. A node whose policy
# differs is locked to mode 0000 while it is restored so a failed or
# interrupted replay never leaves it at the creation policy.
node_policy_has_extended_acl() {
  local line
  while IFS= read -r line; do
    case "$line" in
      ''|'#'*) continue ;;
      user::*|group::*|other::*) continue ;;
      *) return 0 ;;
    esac
  done <<<"$1"
  return 1
}
node_policy_ls_has_acl() {
  local listing mode
  listing=$(LC_ALL=C ls -ld -- "$1" 2>/dev/null) || return 2
  read -r mode _ <<<"$listing"
  [[ "$mode" == *+ ]]
}
# 0 when the path has an extended ACL, 1 when it does not, 2 when it cannot be
# inspected.
node_policy_path_has_extended_acl() {
  local path=$1 acl_text acl_status=0
  if command -v getfacl >/dev/null 2>&1; then
    if ! acl_text=$(getfacl -cpn -- "$path" 2>/dev/null); then
      return 2
    fi
    if node_policy_has_extended_acl "$acl_text"; then
      return 0
    fi
    return 1
  fi
  node_policy_ls_has_acl "$path" || acl_status=$?
  return "$acl_status"
}
snapshot_node_policy() {
  local path=$1 policy acl_text acl_file acl_status=0 guard pci_bdf= pci_identity
  if [ ! -e "$path" ] && [ ! -L "$path" ]; then
    return 0
  fi
  if ! policy=$(stat -Lc '%u:%g:%a' -- "$path" 2>/dev/null) ||
     ! [[ "$policy" =~ ^[0-9]+:[0-9]+:[0-7]{1,4}$ ]]; then
    echo "ABORT: could not snapshot the device-node policy for $path." >&2
    return 1
  fi
  saved_node_policies[$path]=$policy
  if command -v getfacl >/dev/null 2>&1; then
    if ! acl_text=$(getfacl -cpn -- "$path" 2>/dev/null); then
      echo "ABORT: could not snapshot the device-node ACL for $path." >&2
      return 1
    fi
    if node_policy_has_extended_acl "$acl_text"; then
      acl_file="$rollback_dir/node-acl.${#saved_node_policies[@]}"
      if ! printf '%s\n' "$acl_text" > "$acl_file"; then
        echo "ABORT: could not record the device-node ACL for $path." >&2
        return 1
      fi
      saved_node_acl_states[$path]=saved
      saved_node_acl_files[$path]=$acl_file
    else
      saved_node_acl_states[$path]=none
    fi
  else
    node_policy_ls_has_acl "$path" || acl_status=$?
    case "$acl_status" in
      0)
        echo "ABORT: extended ACL on $path cannot be saved without getfacl." >&2
        return 1 ;;
      1) saved_node_acl_states[$path]=none ;;
      *)
        echo "ABORT: could not inspect the device-node ACL for $path." >&2
        return 1 ;;
    esac
  fi
  guard=${saved_node_guards[$path]:-}
  if [ -n "$guard" ]; then
    pci_bdf=${guard##*/}
  elif [ -n "${saved_node_drm_bdfs[$path]:-}" ]; then
    pci_bdf=${saved_node_drm_bdfs[$path]}
  fi
  if [ -n "$pci_bdf" ]; then
    if ! pci_identity=$(pci_device_identity "$pci_bdf"); then
      echo "ABORT: could not identify the PCI device for $path." >&2
      return 1
    fi
    saved_node_pci_bdfs[$path]=$pci_bdf
    saved_node_pci_identities[$path]=$pci_identity
  fi
}
# Mirrors tools/bind_dev_nodes.sh alias_source(); the helper is installed
# standalone, so the mapping stays local.
alias_source_path() {
  case "$1" in
    nvidiactl) printf '%s\n' /dev/nvidia-rs-rmapi-ctl ;;
    nvidia-uvm) printf '%s\n' /dev/nvidia-rs-uvm ;;
    nvidia-modeset) printf '%s\n' /dev/nvidia-rs-modeset ;;
    nvidia[0-9]*)
      [[ "${1#nvidia}" =~ ^(0|[1-9][0-9]*)$ ]] || return 1
      printf '/dev/nvidia-rs-rmapi-gpu%s\n' "${1#nvidia}" ;;
    *) return 1 ;;
  esac
}
# A failed node-policy replay leaves its snapshot under a root-only directory
# so a retry restores the recorded policy instead of adopting the restricted
# node state as its new baseline. It is removed only after recovery is
# verified (or once the old modules are unloaded and no rollback can run).
load_node_policy_snapshot() {
  local meta line rec path policy acl_state acl_name guard drm_bdf pci_bdf pci_identity acl_file
  local alias source alias_bdf alias_minor alias_identity extra expected_source version_seen=0
  local binding_bdf binding_minor binding_identity persistenced_state existing vf_bdf vf_count
  meta=$(sudo cat -- "$node_policy_state_dir/snapshot" 2>/dev/null) || return 1
  [ -n "$meta" ] || return 1
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    case "$line" in
      version\|*)
        IFS='|' read -r rec version extra <<<"$line"
        if [ "$version_seen" != 0 ] || [ "$version" != 1 ] || [ -n "${extra:-}" ]; then
          return 1
        fi
        version_seen=1 ;;
      alias\|*)
        IFS='|' read -r rec alias source alias_bdf alias_minor alias_identity extra <<<"$line"
        [ -z "${extra:-}" ] || return 1
        [[ "$alias" =~ ^(nvidiactl|nvidia-uvm|nvidia-modeset|nvidia(0|[1-9][0-9]*))$ ]] || return 1
        [ -z "${saved_alias_sources[$alias]:-}" ] || return 1
        expected_source=$(alias_source_path "$alias") || return 1
        [ "$source" = "$expected_source" ] || return 1
        case "$alias" in
          nvidia[0-9]*)
            [[ "$alias_bdf" =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]] || return 1
            [ "$alias_minor" = "${alias#nvidia}" ] || return 1
            [[ "$alias_identity" =~ ^0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+$ ]] || return 1
            saved_alias_bdfs[$alias]=$alias_bdf
            saved_alias_minors[$alias]=$alias_minor
            saved_alias_pci_identities[$alias]=$alias_identity ;;
          *)
            if [ -n "$alias_bdf" ] || [ -n "$alias_minor" ] || [ -n "$alias_identity" ]; then
              return 1
            fi ;;
        esac
        saved_alias_sources[$alias]=$source ;;
      binding\|*)
        IFS='|' read -r rec binding_bdf binding_minor binding_identity extra <<<"$line"
        [ -z "${extra:-}" ] || return 1
        [[ "$binding_bdf" =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]] || return 1
        [[ "$binding_minor" =~ ^(0|[1-9][0-9]*)$ ]] || return 1
        [[ "$binding_identity" =~ ^0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+$ ]] || return 1
        [ -z "${retained_binding_minors[$binding_bdf]:-}" ] || return 1
        for existing in "${!retained_binding_minors[@]}"; do
          [ "${retained_binding_minors[$existing]}" != "$binding_minor" ] || return 1
        done
        retained_binding_minors[$binding_bdf]=$binding_minor
        retained_binding_identities[$binding_bdf]=$binding_identity ;;
      vf\|*)
        IFS='|' read -r rec vf_bdf vf_count extra <<<"$line"
        [ -z "${extra:-}" ] || return 1
        [[ "$vf_bdf" =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]] || return 1
        [[ "$vf_count" =~ ^(0|[1-9][0-9]*)$ ]] || return 1
        [ -z "${retained_vf_counts[$vf_bdf]:-}" ] || return 1
        retained_vf_counts[$vf_bdf]=$vf_count ;;
      persistenced\|*)
        # Older snapshots kept the restart obligation inside the layout
        # snapshot; honor it and move it to the separate record below.
        IFS='|' read -r rec persistenced_state extra <<<"$line"
        [ "$persistenced_state" = restart ] && [ -z "${extra:-}" ] || return 1
        [ "$retained_persistenced_restart" = 0 ] || return 1
        retained_persistenced_restart=1 ;;
      /*)
        IFS='|' read -r path policy acl_state acl_name guard drm_bdf pci_bdf pci_identity extra <<<"$line"
        [ -z "${extra:-}" ] || return 1
        [[ "$path" == /dev/* ]] || return 1
        [[ "$policy" =~ ^[0-9]+:[0-9]+:[0-7]{1,4}$ ]] || return 1
        saved_node_policies[$path]=$policy
        if [ -n "$guard" ]; then
          saved_node_guards[$path]=$guard
        fi
        if [ -n "$drm_bdf" ]; then
          saved_node_drm_bdfs[$path]=$drm_bdf
        fi
        # A guarded policy is only replayable while the PCI device it was
        # captured from is still at the recorded address.
        if [ -n "$pci_bdf" ]; then
          [[ "$pci_bdf" =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]] || return 1
          [[ "$pci_identity" =~ ^0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+$ ]] || return 1
          if [ -n "$guard" ] && [ "${guard##*/}" != "$pci_bdf" ]; then
            return 1
          fi
          if [ -n "$drm_bdf" ] && [ "$drm_bdf" != "$pci_bdf" ]; then
            return 1
          fi
          saved_node_pci_bdfs[$path]=$pci_bdf
          saved_node_pci_identities[$path]=$pci_identity
        elif [ -n "$guard" ] || [ -n "$drm_bdf" ] || [ -n "$pci_identity" ]; then
          return 1
        fi
        case "$acl_state" in
          saved)
            [[ "$acl_name" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || return 1
            acl_file="$rollback_dir/$acl_name"
            sudo cat -- "$node_policy_state_dir/$acl_name" > "$acl_file" || return 1
            saved_node_acl_states[$path]=saved
            saved_node_acl_files[$path]=$acl_file
            node_policy_loaded_acl_names+=("$acl_name") ;;
          none|unavailable)
            saved_node_acl_states[$path]=$acl_state ;;
          *) return 1 ;;
        esac ;;
      *) return 1 ;;
    esac
  done <<<"$meta"
  [ "$version_seen" = 1 ] || return 1
  for vf_bdf in "${!retained_vf_counts[@]}"; do
    [ -n "${retained_binding_minors[$vf_bdf]:-}" ] || return 1
  done
  for alias in "${!saved_alias_sources[@]}"; do
    alias_bdf=${saved_alias_bdfs[$alias]:-}
    if [ -n "$alias_bdf" ] && [ -n "${retained_binding_minors[$alias_bdf]:-}" ]; then
      [ "${retained_binding_minors[$alias_bdf]}" = "${saved_alias_minors[$alias]}" ] || return 1
      [ "${retained_binding_identities[$alias_bdf]}" = "${saved_alias_pci_identities[$alias]}" ] || return 1
    fi
  done
  for path in "${!saved_node_pci_bdfs[@]}"; do
    pci_bdf=${saved_node_pci_bdfs[$path]}
    if [ -n "${retained_binding_minors[$pci_bdf]:-}" ]; then
      [ "${retained_binding_identities[$pci_bdf]}" = "${saved_node_pci_identities[$path]}" ] || return 1
    fi
  done
  for alias in "${!saved_alias_sources[@]}"; do
    path=/dev/$alias
    [ -n "${saved_node_policies[$path]:-}" ] || continue
    if [ -n "${saved_alias_bdfs[$alias]:-}" ]; then
      [ "${saved_node_guards[$path]:-}" = "/sys/bus/pci/drivers/nvidia_rs/${saved_alias_bdfs[$alias]}" ] || return 1
      [ "${saved_node_pci_bdfs[$path]:-}" = "${saved_alias_bdfs[$alias]}" ] || return 1
      [ "${saved_node_pci_identities[$path]:-}" = "${saved_alias_pci_identities[$alias]}" ] || return 1
    fi
  done
  node_policy_state_loaded=1
  node_policy_recovery_pending=1
  if [ "$retained_persistenced_restart" = 1 ]; then
    persistenced_restart_owed=1
  fi
}

# Loads the retained snapshot (if one exists) before the layout checks, so a
# retry knows which GPU PCI bindings it must recover.
load_retained_node_policy_snapshot() {
  if ! load_node_policy_snapshot; then
    if sudo test -e "$node_policy_state_dir/snapshot"; then
      echo "ABORT: could not load the retained device-node policy snapshot at $node_policy_state_dir/snapshot; its recovery state remains unchanged and must be preserved until rollback recovery is verified." >&2
      return 1
    fi
    saved_node_policies=()
    saved_node_acl_states=()
    saved_node_acl_files=()
    saved_node_guards=()
    saved_node_drm_bdfs=()
    saved_node_pci_bdfs=()
    saved_node_pci_identities=()
    saved_alias_sources=()
    saved_alias_bdfs=()
    saved_alias_minors=()
    saved_alias_pci_identities=()
    retained_binding_minors=()
    retained_binding_identities=()
    retained_vf_counts=()
    retained_persistenced_restart=0
  fi
}
persist_node_policy_snapshot() {
  local path acl_state acl_file acl_name alias meta=$'version|1\n' meta_file old_name
  local generation=a index=0 dev bdf minor identity
  [ "${#saved_node_policies[@]}" -gt 0 ] || [ "${#saved_alias_sources[@]}" -gt 0 ] || [ "${#saved_vf_counts[@]}" -gt 0 ] || return 0
  # Alternate between two complete ACL generations so a retry never truncates
  # an ACL file the committed snapshot still references.
  for old_name in "${node_policy_loaded_acl_names[@]}"; do
    case "$old_name" in
      node-acl.a.*) generation=b ;;
    esac
  done
  if [ "$node_policy_state_loaded" != 1 ]; then
    sudo rm -rf -- "$node_policy_state_dir" || return 1
  fi
  if ! sudo install -d -m 0700 -- "$node_policy_state_dir"; then
    echo "ABORT: could not create the device-node policy snapshot directory." >&2
    return 1
  fi
  node_policy_state_staged=1
  for path in "${!saved_node_policies[@]}"; do
    acl_state=${saved_node_acl_states[$path]:-none}
    acl_name=-
    if [ "$acl_state" = saved ]; then
      acl_file=${saved_node_acl_files[$path]}
      index=$((index + 1))
      acl_name="node-acl.${generation}.${index}"
      if ! sudo install -m 0600 /dev/null "$node_policy_state_dir/$acl_name" >/dev/null ||
         ! sudo tee "$node_policy_state_dir/$acl_name" < "$acl_file" >/dev/null; then
        echo "ABORT: could not save the device-node ACL snapshot for $path." >&2
        return 1
      fi
    fi
    meta+="${path}|${saved_node_policies[$path]}|${acl_state}|${acl_name}|${saved_node_guards[$path]:-}|${saved_node_drm_bdfs[$path]:-}|${saved_node_pci_bdfs[$path]:-}|${saved_node_pci_identities[$path]:-}"$'\n'
  done
  for alias in "${!saved_alias_sources[@]}"; do
    meta+="alias|${alias}|${saved_alias_sources[$alias]}|${saved_alias_bdfs[$alias]:-}|${saved_alias_minors[$alias]:-}|${saved_alias_pci_identities[$alias]:-}"$'\n'
  done
  for dev in "${!saved_bindings[@]}"; do
    bdf=${dev##*/}
    minor=${saved_minors[$dev]:-}
    identity=${saved_pci_identities[$bdf]:-}
    [ -n "$minor" ] && [ -n "$identity" ] || continue
    meta+="binding|${bdf}|${minor}|${identity}"$'\n'
  done
  for dev in "${!saved_vf_counts[@]}"; do
    meta+="vf|${dev##*/}|${saved_vf_counts[$dev]}"$'\n'
  done
  meta_file="$rollback_dir/node-policy-snapshot"
  if ! printf '%s' "$meta" > "$meta_file" ||
     ! sudo install -m 0600 /dev/null "$node_policy_state_dir/snapshot.tmp" >/dev/null ||
     ! sudo tee "$node_policy_state_dir/snapshot.tmp" < "$meta_file" >/dev/null ||
     ! sudo mv -f -- "$node_policy_state_dir/snapshot.tmp" "$node_policy_state_dir/snapshot"; then
    echo "ABORT: could not save the device-node policy snapshot." >&2
    return 1
  fi
  node_policy_state_saved=1
  # The committed metadata now names the new generation; the previous one is
  # no longer referenced.
  for old_name in "${node_policy_loaded_acl_names[@]}"; do
    [ -n "$old_name" ] || continue
    case "$old_name" in
      node-acl.${generation}.*) continue ;;
    esac
    sudo rm -f -- "$node_policy_state_dir/$old_name" 2>/dev/null || true
  done
  node_policy_loaded_acl_names=()
}
add_node_policy_path() {
  local path=$1 guard=${2:-}
  node_policy_paths+=("$path")
  if [ -n "$guard" ]; then
    if [ -n "${saved_node_policies[$path]:-}" ]; then
      if [ -z "${saved_node_pci_bdfs[$path]:-}" ] ||
         [ "${guard##*/}" != "${saved_node_pci_bdfs[$path]}" ]; then
        if [ "$node_policy_association_conflict" != 1 ]; then
          echo "ABORT: the retained device-node policy for $path no longer matches the PCI device at ${guard##*/}." >&2
        fi
        node_policy_association_conflict=1
        return 0
      fi
    fi
    saved_node_guards[$path]=$guard
  elif [ -n "${saved_node_policies[$path]:-}" ] &&
       [ -n "${saved_node_guards[$path]:-}" ]; then
    if [ "$node_policy_association_conflict" != 1 ]; then
      echo "ABORT: the retained device-node policy for $path lost its PCI device association." >&2
    fi
    node_policy_association_conflict=1
  fi
}
collect_drm_node_policy_paths() {
  local entry name path device_dir bdf guard drm_dev major minor expected
  for entry in /sys/class/drm/card[0-9]* /sys/class/drm/renderD[0-9]*; do
    [ -e "$entry" ] || continue
    name=${entry##*/}
    path=/dev/dri/$name
    [ -e "$path" ] || [ -L "$path" ] || continue
    device_dir=$(readlink -f "$entry/device" 2>/dev/null) || continue
    bdf=${device_dir##*/}
    guard=/sys/bus/pci/drivers/nvidia_rs/$bdf
    [ -n "${saved_bindings[$guard]:-}" ] || continue
    [ -L "$device_dir/driver" ] || continue
    [ "$(readlink -f "$device_dir/driver" 2>/dev/null)" = "/sys/bus/pci/drivers/nvidia_rs" ] || continue
    drm_dev=$(cat "$entry/dev" 2>/dev/null) || continue
    IFS=: read -r major minor <<<"$drm_dev"
    [[ "$major" =~ ^[0-9]+$ && "$minor" =~ ^[0-9]+$ ]] || continue
    expected=$(printf '%x:%x' "$((10#$major))" "$((10#$minor))")
    [ "$(stat -Lc '%t:%T' "$path" 2>/dev/null || true)" = "$expected" ] || continue
    add_node_policy_path "$path" "$guard"
    saved_node_drm_bdfs[$path]=$bdf
  done
}
# Retained aliases are processed by saved GPU minor so recovery offers the
# driver's lowest-free-minor allocator the aliases in ascending order; named
# control aliases keep a deterministic order ahead of the numbered ones.
sorted_saved_alias_names() {
  local alias
  [ "$#" -gt 0 ] || return 0
  for alias in "$@"; do
    if [ -n "${saved_alias_bdfs[$alias]:-}" ]; then
      printf '%s\t%s\n' "${saved_alias_minors[$alias]}" "$alias"
    else
      printf '%s\t%s\n' -1 "$alias"
    fi
  done | sort -t$'\t' -k1,1n -k2,2 | cut -f2-
}
# A rollback that exhausts its bind attempts leaves the original GPU
# unbound while its retained alias obligation and policy snapshot remain. A
# retry recovers that state by rebinding the PCI device only while its
# attributes still match the snapshotted identity and its saved minor is still
# the next free one; a replacement device at the address stays refused.
recover_retained_binding() {
  local alias=$1 bdf=$2 minor=$3 identity=$4
  local dev=/sys/bus/pci/drivers/nvidia_rs/$bdf recovered_binding
  local -A layout_changed=()
  saved_pci_identities[$bdf]=$identity
  saved_minors[$dev]=$minor
  # restore_gpu_binding verifies the PCI identity, the next free minor and the
  # resulting binding before the recovered device joins this run's snapshot.
  if ! restore_gpu_binding "$dev" "$minor"; then
    if [ "${bind_issued:-0}" = 1 ]; then
      # The bind write can queue a udev add event even when its verification
      # failed; drain it before the EXIT trap restricts the recreated nodes.
      if ! settle_restored_node_udev; then
        echo "ABORT: could not wait for udev to process the device nodes recreated for $bdf." >&2
      fi
    fi
    if [ -n "$alias" ]; then
      echo "ABORT: the retained device alias /dev/$alias could not be recovered to $bdf." >&2
    else
      echo "ABORT: the retained GPU binding $bdf could not be recovered to its original GPU minor $minor." >&2
    fi
    return 1
  fi
  # The bind recreated its device nodes with the driver's creation policy.
  # Wait for udev's add events before restoring the saved access policy, so a
  # creation rule cannot widen a node afterwards; the temporary recovery rule
  # kept the nodes locked while the saved policy was pending.
  if ! settle_restored_node_udev; then
    echo "ABORT: could not wait for udev to process the device nodes recreated for $bdf." >&2
    return 1
  fi
  if ! restore_node_policies early "$bdf"; then
    restrict_recovered_node_policies || true
    echo "ABORT: could not restore the device nodes recreated for $bdf to their retained policy." >&2
    return 1
  fi
  # The snapshot baseline is the binding identity restore_gpu_binding verified.
  # An independent read could adopt a successor binding and let later rollback
  # prepare or detach it. (verified_bindings is populated by that helper;
  # fall back to a fresh identity read only for the recovered instance.)
  recovered_binding=${verified_bindings[$dev]:-}
  if [ -z "$recovered_binding" ]; then
    recovered_binding=$(binding_identity "$dev" 2>/dev/null || true)
  fi
  if [ -z "$recovered_binding" ]; then
    echo "ABORT: could not identify the recovered PCI binding for $bdf." >&2
    return 1
  fi
  if ! binding_matches_identity "$dev" "$recovered_binding"; then
    echo "ABORT: the recovered PCI binding for $bdf changed before it could be recorded." >&2
    return 1
  fi
  saved_bindings[$dev]=$recovered_binding
  bound+=("$dev")
  minor_devices[$minor]=$dev
  record_native_gpu_binding "$bdf" "$minor"
}
# The driver assigns the lowest free GPU minor on each bind, so recovered
# bindings are rebound in saved-minor order; a higher minor cannot bind before
# the lower ones are present.
sorted_retained_recovery_bdfs() {
  local minor
  for minor in "${!retained_recovery_minors[@]}"; do
    printf '%s\t%s\n' "$minor" "${retained_recovery_minors[$minor]}"
  done | sort -t$'\t' -k1,1n -k2,2
}
recover_retained_bindings() {
  local minor bdf alias
  [ "${#retained_recovery_bdfs[@]}" -gt 0 ] || return 0
  while IFS=$'\t' read -r minor bdf; do
    [ -n "$bdf" ] || continue
    alias=${retained_recovery_alias_for_bdf[$bdf]:-}
    recover_retained_binding "$alias" "$bdf" "$minor" \
      "${retained_recovery_bdfs[$bdf]}" || return 1
  done <<< "$(sorted_retained_recovery_bdfs)"
  restore_recovery_device_creation || true
}
# Retained alias obligations must still match the bound devices and PCI
# attributes they were recorded for. An alias the retry no longer lists as
# mounted still owes publication and is queued for restoration; a fresh
# snapshot records the same association for every mounted alias. Validation
# never changes a live binding: an original GPU left unbound by a failed
# rollback is recorded for recovery in saved-minor order and rebound only
# after the rest of the retained layout has been validated.
validate_alias_obligations() {
  local alias path source bdf minor identity dev
  local -A current_aliases=()
  retained_recovery_bdfs=()
  retained_recovery_minors=()
  retained_recovery_alias_for_bdf=()
  for alias in "${aliases[@]}"; do
    current_aliases[$alias]=1
  done
  while IFS= read -r alias; do
    [ -n "$alias" ] || continue
    path=/dev/$alias
    source=${saved_alias_sources[$alias]}
    bdf=${saved_alias_bdfs[$alias]:-}
    if [ -n "$bdf" ]; then
      minor=${saved_alias_minors[$alias]}
      identity=${saved_alias_pci_identities[$alias]}
      dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
      if [ -z "${saved_bindings[$dev]:-}" ]; then
        if [ "$(pci_device_identity "$bdf" 2>/dev/null || true)" != "$identity" ] ||
           [ -n "${current_aliases[$alias]:-}" ]; then
          echo "ABORT: the retained device alias $path no longer matches its snapshotted PCI device." >&2
          return 1
        fi
        if [ -n "${retained_recovery_bdfs[$bdf]:-}" ] ||
           [ -n "${retained_recovery_minors[$minor]:-}" ]; then
          echo "ABORT: the retained device aliases do not map to unique GPU minors and PCI devices." >&2
          return 1
        fi
        retained_recovery_bdfs[$bdf]=$identity
        retained_recovery_minors[$minor]=$bdf
        retained_recovery_alias_for_bdf[$bdf]=$alias
        saved_minors[$dev]=$minor
        saved_pci_identities[$bdf]=$identity
      elif [ "${saved_minors[$dev]:-}" != "$minor" ] ||
           [ "$(pci_device_identity "$bdf" 2>/dev/null || true)" != "$identity" ]; then
        echo "ABORT: the retained device alias $path no longer matches its snapshotted PCI device." >&2
        return 1
      fi
      if [ -n "${current_aliases[$alias]:-}" ]; then
        if [ "${alias_bdfs[$alias]:-}" != "$bdf" ]; then
          echo "ABORT: the retained device alias $path no longer matches its snapshotted PCI device." >&2
          return 1
        fi
      else
        alias_bdfs[$alias]=$bdf
        alias_restore_attempts+=("$alias")
      fi
      if [ -n "${saved_node_policies[$path]:-}" ]; then
        if [ "${saved_node_guards[$path]:-}" != "$dev" ] ||
           [ "${saved_node_pci_bdfs[$path]:-}" != "$bdf" ] ||
           [ "${saved_node_pci_identities[$path]:-}" != "$identity" ]; then
          echo "ABORT: the retained device-node policy for $path no longer matches its snapshotted PCI device." >&2
          return 1
        fi
      fi
    elif [ -n "${current_aliases[$alias]:-}" ]; then
      if [ -n "${alias_bdfs[$alias]:-}" ]; then
        echo "ABORT: the retained device alias $path changed its snapshotted PCI association." >&2
        return 1
      fi
    else
      alias_restore_attempts+=("$alias")
    fi
  done <<< "$(sorted_saved_alias_names "${!saved_alias_sources[@]}")"
  for alias in "${aliases[@]}"; do
    [ -z "${saved_alias_sources[$alias]:-}" ] || continue
    if [ "$node_policy_state_loaded" = 1 ]; then
      echo "ABORT: /dev/$alias is not part of the retained device-node policy snapshot." >&2
      return 1
    fi
    source=$(alias_source_path "$alias") || return 1
    bdf=
    minor=
    identity=
    case "$alias" in
      nvidia[0-9]*)
        bdf=${alias_bdfs[$alias]:-}
        if [ -z "$bdf" ]; then
          echo "ABORT: could not verify the PCI device behind /dev/$alias." >&2
          return 1
        fi
        minor=${alias#nvidia}
        dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
        if [ "${saved_minors[$dev]:-}" != "$minor" ] ||
           [ -z "${saved_pci_identities[$bdf]:-}" ]; then
          echo "ABORT: could not verify the PCI device behind /dev/$alias." >&2
          return 1
        fi
        identity=${saved_pci_identities[$bdf]} ;;
    esac
    saved_alias_sources[$alias]=$source
    if [ -n "$bdf" ]; then
      saved_alias_bdfs[$alias]=$bdf
      saved_alias_minors[$alias]=$minor
      saved_alias_pci_identities[$alias]=$identity
    fi
  done
}
node_policy_alias_is_native() {
  local alias=$1 path=/dev/$1
  case "$alias" in
    nvidia[0-9]*) is_native_gpu_node "$alias" ;;
    nvidiactl)
      [ ! -L "$path" ] && [ -c "$path" ] &&
        [ "$(stat -Lc '%t:%T' "$path" 2>/dev/null || true)" = "c3:ff" ] ;;
    *) return 1 ;;
  esac
}
node_policy_access_equal() {
  local first=$1 second=$2
  [ "${saved_node_policies[$first]}" = "${saved_node_policies[$second]}" ] || return 1
  [ "${saved_node_acl_states[$first]:-none}" = "${saved_node_acl_states[$second]:-none}" ] || return 1
  if [ "${saved_node_acl_states[$first]:-none}" = saved ]; then
    cmp -s "${saved_node_acl_files[$first]}" "${saved_node_acl_files[$second]}" || return 1
  fi
  return 0
}
# A stale alias mount and its live source become one inode when rollback
# republishes the alias from the live source. Conflicting access policies on
# the two paths would let the final replay overwrite the source restriction.
validate_alias_policy_conflicts() {
  local alias path source
  for alias in "${!saved_alias_sources[@]}"; do
    path=/dev/$alias
    source=${saved_alias_sources[$alias]}
    [ -n "${saved_node_policies[$path]:-}" ] || continue
    [ -n "${saved_node_policies[$source]:-}" ] || continue
    node_policy_alias_is_native "$alias" && continue
    if ! node_policy_access_equal "$path" "$source"; then
      echo "ABORT: the saved alias $path and its source $source have conflicting access policies." >&2
      return 1
    fi
  done
  return 0
}
# A retained guarded policy belongs to the PCI attributes it was captured
# from. Compare them live before the retry publishes the snapshot or starts
# teardown, so a different device at the same address is never detached or
# replayed under the old policy through the fresh binding baseline.
validate_retained_pci_devices() {
  local path
  for path in "${!saved_node_policies[@]}"; do
    [ -n "${saved_node_pci_bdfs[$path]:-}" ] || continue
    if ! node_policy_pci_matches "$path"; then
      echo "ABORT: the retained device-node policy for $path no longer matches the PCI device at ${saved_node_pci_bdfs[$path]}." >&2
      return 1
    fi
  done
  return 0
}
# A retained PCI binding/minor record keeps the original GPU recoverable even
# when userspace reached it through native nodes without a mounted alias. A
# bound device must still carry its recorded minor and PCI identity; an
# unbound device is queued for saved-minor recovery only while its live PCI
# identity still matches the snapshot.
validate_retained_bindings() {
  local bdf dev minor identity live
  for bdf in "${!retained_binding_minors[@]}"; do
    dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
    minor=${retained_binding_minors[$bdf]}
    identity=${retained_binding_identities[$bdf]}
    if [ -n "${saved_bindings[$dev]:-}" ]; then
      if [ "${saved_minors[$dev]:-}" != "$minor" ] ||
         [ "${saved_pci_identities[$bdf]:-}" != "$identity" ]; then
        echo "ABORT: the retained GPU binding $bdf no longer matches its snapshotted GPU minor and PCI device." >&2
        return 1
      fi
      continue
    fi
    live=$(pci_device_identity "$bdf" 2>/dev/null || true)
    if [ "$live" != "$identity" ]; then
      echo "ABORT: the retained GPU binding $bdf no longer matches its snapshotted PCI device." >&2
      return 1
    fi
    if [ -n "${retained_recovery_bdfs[$bdf]:-}" ]; then
      if [ "${retained_recovery_minors[$minor]:-}" != "$bdf" ] ||
         [ "${retained_recovery_bdfs[$bdf]}" != "$identity" ]; then
        echo "ABORT: the retained device aliases and GPU bindings do not map to unique GPU minors and PCI devices." >&2
        return 1
      fi
      continue
    fi
    if [ -n "${retained_recovery_minors[$minor]:-}" ]; then
      echo "ABORT: the retained GPU bindings do not map to unique GPU minors and PCI devices." >&2
      return 1
    fi
    retained_recovery_bdfs[$bdf]=$identity
    retained_recovery_minors[$minor]=$bdf
    saved_minors[$dev]=$minor
    saved_pci_identities[$bdf]=$identity
  done
  return 0
}
# A retained VF count belongs to the recovery layout: a serialized retry must
# see the same enabled VFs as the snapshot instead of adopting a reduced count
# left by a partially restored PF as its new baseline. An operator who has
# intentionally left the PF's VFs disabled can release the recorded count with
# RECONCILE_VF_COUNTS=1 once the live count is 0.
enforce_retained_vf_counts() {
  local bdf dev expected actual
  for bdf in "${!retained_vf_counts[@]}"; do
    dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
    expected=${retained_vf_counts[$bdf]}
    if [ -z "${saved_bindings[$dev]:-}" ]; then
      echo "ABORT: the enabled VF count for $bdf cannot be verified: its snapshotted binding is not restored." >&2
      return 1
    fi
    if ! actual=$(cat "$dev/sriov_numvfs" 2>/dev/null) || ! [[ "$actual" =~ ^(0|[1-9][0-9]*)$ ]]; then
      echo "ABORT: the enabled VF count for $bdf could not be read." >&2
      return 1
    fi
    if [ "$actual" != "$expected" ]; then
      if [ "${RECONCILE_VF_COUNTS:-0}" = 1 ] && [ "$actual" = 0 ]; then
        echo "note: reconciling the retained VF count for $bdf from $expected to 0 (all VFs disabled)." >&2
        retained_vf_counts[$bdf]=0
        saved_vf_counts[$dev]=0
        continue
      fi
      echo "ABORT: the enabled VF count for $bdf changed since the rollback snapshot: expected $expected, found $actual. The installer refuses PF teardown while SR-IOV VFs are enabled because nvidia_rs may disable them on unbind and the installer does not recreate them. Disable all VFs and rerun with RECONCILE_VF_COUNTS=1 to release the recorded count." >&2
      return 1
    fi
    saved_vf_counts[$dev]=$expected
  done
  return 0
}
# nv_rs_remove() disables a PF's SR-IOV VFs on a deferred workqueue unless
# the kernel's pci_vfs_assigned() reports guest-assigned VFs
# (PCI_DEV_FLAGS_ASSIGNED), and the installer does not recreate them. A VF's
# sysfs driver link does not establish that flag (for example pci-stub binds
# without setting it), and sysfs does not expose it, so refuse teardown while
# a PF has any enabled VFs.
# A retained VF count makes disabling the VFs insufficient on the next run
# until RECONCILE_VF_COUNTS=1 releases the recorded count.
vf_reconcile_hint() {
  if [ -n "${retained_vf_counts[$1]:-}" ]; then
    printf '%s' " Set RECONCILE_VF_COUNTS=1 on the rerun to release the retained VF count."
  fi
}
vf_teardown_refusal() {
  echo "ABORT: $1 has $2 enabled SR-IOV VFs$3. The installer cannot verify that the kernel counts them as guest-assigned, so nvidia_rs may disable them on unbind and they are not recreated. Disable them with 'echo 0 | sudo tee /sys/bus/pci/devices/$1/sriov_numvfs' and rerun.$(vf_reconcile_hint "$1")" >&2
}
validate_vf_teardown_safety() {
  local dev bdf count
  for dev in "${!saved_vf_counts[@]}"; do
    count=${saved_vf_counts[$dev]}
    [ "$count" -gt 0 ] || continue
    bdf=${dev##*/}
    vf_teardown_refusal "$bdf" "$count" ""
    return 1
  done
  return 0
}
# The snapshot guard above only covers the recorded VF count. A PF exposing
# sriov_numvfs can have VFs enabled between the snapshot and the unbind, and
# nv_rs_remove() disables enabled VFs on a deferred workqueue. Re-read the live
# count immediately before the address-based unbind and refuse teardown while
# any VF is enabled or the count cannot be read.
validate_live_vf_count_before_unbind() {
  local bdf=$1 pci_dev count
  pci_dev=/sys/bus/pci/devices/$bdf
  [ -e "$pci_dev/sriov_numvfs" ] || return 0
  if ! count=$(cat "$pci_dev/sriov_numvfs" 2>/dev/null) ||
     ! [[ "$count" =~ ^(0|[1-9][0-9]*)$ ]]; then
    echo "ABORT: the enabled VF count for $bdf could not be read before unbind. Verify its SR-IOV configuration and rerun." >&2
    return 1
  fi
  [ "$count" = 0 ] && return 0
  vf_teardown_refusal "$bdf" "$count" " before unbind"
  return 1
}
snapshot_node_policies() {
  local name path dev minor guard bdf
  validate_alias_obligations || return 1
  node_policy_paths=()
  for name in "${!native_bdfs[@]}"; do
    add_node_policy_path "/dev/$name" "/sys/bus/pci/drivers/nvidia_rs/${native_bdfs[$name]}"
  done
  if [ -c /dev/nvidiactl ] &&
     [ "$(stat -Lc '%t:%T' /dev/nvidiactl 2>/dev/null || true)" = "c3:ff" ]; then
    add_node_policy_path /dev/nvidiactl
  fi
  for path in /dev/nvidia-rsctl /dev/nvidia-rs-*; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    guard=
    case "${path##*/}" in
      nvidia-rs-rmapi-gpu[0-9]*)
        minor=${path##*nvidia-rs-rmapi-gpu}
        if [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]]; then
          # Ownership comes from the device that live-owns the minor. When no
          # live device owns it yet, keep the retained association only for
          # a device awaiting recovered binding in this install; a different
          # live owner is a conflict (add_node_policy_path aborts) and must
          # never be attributed to the live owner.
          guard=${minor_devices[$minor]:-}
          if [ -z "$guard" ]; then
            if [ -n "${retained_recovery_minors[$minor]:-}" ]; then
              guard=/sys/bus/pci/drivers/nvidia_rs/${retained_recovery_minors[$minor]}
            else
              for dev in "${!saved_minors[@]}"; do
                if [ "${saved_minors[$dev]}" = "$minor" ]; then
                  guard=$dev
                  break
                fi
              done
            fi
          fi
        fi ;;
      nvidia-rs-*)
        bdf=${path##*/nvidia-rs-}
        dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
        if [ -n "${saved_bindings[$dev]:-}" ]; then
          guard=$dev
        fi ;;
    esac
    add_node_policy_path "$path" "$guard"
  done
  for name in "${aliases[@]}"; do
    guard=
    if [ -n "${alias_bdfs[$name]:-}" ]; then
      guard=/sys/bus/pci/drivers/nvidia_rs/${alias_bdfs[$name]}
    fi
    add_node_policy_path "/dev/$name" "$guard"
  done
  for path in /dev/nvidia-caps/nvidia-cap*; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    add_node_policy_path "$path"
  done
  collect_drm_node_policy_paths
  if [ "$node_policy_association_conflict" = 1 ]; then
    return 1
  fi
  for path in "${node_policy_paths[@]}"; do
    if [ -n "${saved_node_policies[$path]:-}" ]; then
      continue
    fi
    snapshot_node_policy "$path" || return 1
  done
  validate_alias_policy_conflicts || return 1
  validate_retained_pci_devices || return 1
  validate_retained_bindings || return 1
  recover_retained_bindings || return 1
  enforce_retained_vf_counts || return 1
  validate_vf_teardown_safety || return 1
  persist_node_policy_snapshot
}
node_policy_drm_matches() {
  local path=$1 bdf=$2 name=${1##*/} device_dir drm_dev major minor expected
  device_dir=$(readlink -f "/sys/class/drm/$name/device" 2>/dev/null) || return 1
  [ "${device_dir##*/}" = "$bdf" ] || return 1
  pci_device_matches_snapshot "$bdf" || return 1
  drm_dev=$(cat "/sys/class/drm/$name/dev" 2>/dev/null) || return 1
  IFS=: read -r major minor <<<"$drm_dev"
  [[ "$major" =~ ^[0-9]+$ && "$minor" =~ ^[0-9]+$ ]] || return 1
  expected=$(printf '%x:%x' "$((10#$major))" "$((10#$minor))")
  [ "$(stat -Lc '%t:%T' "$path" 2>/dev/null || true)" = "$expected" ]
}
verify_node_policy() {
  local path=$1 policy=${saved_node_policies[$1]} current
  local acl_state=${saved_node_acl_states[$1]:-none} acl_text saved_acl
  local drm_bdf=${saved_node_drm_bdfs[$1]:-} acl_status=0
  if ! node_policy_pci_matches "$path"; then
    echo "Could not verify the device-node policy for $path: the PCI device changed." >&2
    return 1
  fi
  if [ -n "$drm_bdf" ] && ! node_policy_drm_matches "$path" "$drm_bdf"; then
    echo "Could not verify the device-node policy for $path: the DRM device changed." >&2
    return 1
  fi
  if ! node_policy_minor_owner_matches "$path"; then
    return 1
  fi
  if ! current=$(stat -Lc '%u:%g:%a' -- "$path" 2>/dev/null); then
    echo "Could not verify the device-node policy for $path." >&2
    return 1
  fi
  if [ "$current" != "$policy" ]; then
    echo "Could not verify the device-node policy for $path: expected $policy, found $current." >&2
    return 1
  fi
  case "$acl_state" in
    none)
      node_policy_path_has_extended_acl "$path"
      acl_status=$?
      if [ "$acl_status" -eq 0 ]; then
        echo "Could not verify the device-node policy for $path: unexpected extended ACL." >&2
        return 1
      elif [ "$acl_status" -eq 2 ]; then
        echo "Could not verify the device-node ACL for $path." >&2
        return 1
      fi ;;
    saved)
      if ! command -v getfacl >/dev/null 2>&1; then
        echo "Could not verify the device-node ACL for $path: getfacl is unavailable." >&2
        return 1
      fi
      if ! acl_text=$(getfacl -cpn -- "$path" 2>/dev/null); then
        echo "Could not verify the device-node ACL for $path." >&2
        return 1
      fi
      if ! saved_acl=$(cat "${saved_node_acl_files[$path]}"); then
        echo "Could not verify the device-node ACL for $path." >&2
        return 1
      fi
      if [ "$acl_text" != "$saved_acl" ]; then
        echo "Could not verify the device-node ACL for $path." >&2
        return 1
      fi ;;
    unavailable)
      echo "Could not verify the device-node ACL for $path: no ACL tooling was available before teardown." >&2
      return 1 ;;
  esac
}
# Whether the node still belongs to the PCI device its retained policy was
# captured from, including the recorded DRM association when there is one.
# A pathname that now names another device's node must be left untouched.
node_policy_device_matches() {
  local path=$1 drm_bdf=${saved_node_drm_bdfs[$path]:-}
  node_policy_pci_matches "$path" || return 1
  [ -z "$drm_bdf" ] || node_policy_drm_matches "$path" "$drm_bdf"
}
# A numbered node pathname is keyed by GPU minor, not by PCI address. A
# concurrent PCI rebind can hand the same minor to another GPU while the saved
# PCI device keeps its identity, so the live minor owner must still be the
# saved device before the pathname is restricted or rewritten.
node_policy_minor_owner_matches() {
  local path=$1 name=${1##*/} minor live dev
  if [[ "$name" =~ ^nvidia-rs-rmapi-gpu([0-9]+)$ ]]; then
    minor=${BASH_REMATCH[1]}
    live=
    for dev in /sys/bus/pci/drivers/nvidia_rs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*; do
      [ -e "$dev" ] || continue
      if [ "$(registered_minor "${dev##*/}" 2>/dev/null || true)" = "$minor" ]; then
        live=$dev
        break
      fi
    done
    if [ -n "$live" ] && [ "${live##*/}" != "${saved_node_pci_bdfs[$path]:-}" ]; then
      echo "Leaving the device-node policy for $path unchanged: its GPU minor is owned by ${live##*/}." >&2
      return 1
    fi
  fi
  if [[ "$name" =~ ^nvidia([0-9]+)$ ]]; then
    minor=${BASH_REMATCH[1]}
    if [ -n "${saved_node_pci_bdfs[$path]:-}" ]; then
      if [ "$(registered_minor "${saved_node_pci_bdfs[$path]}" 2>/dev/null || true)" != "$minor" ]; then
        echo "Leaving the device-node policy for $path unchanged: its GPU minor owner changed." >&2
        return 1
      fi
    fi
  fi
  return 0
}
node_policy_relock() {
  local path=$1
  node_policy_minor_owner_matches "$path" || return 1
  if ! node_policy_device_matches "$path"; then
    echo "Leaving the device-node policy for $path unchanged: its device association changed." >&2
    return 1
  fi
  if ! sudo chmod 0000 -- "$path"; then
    echo "Could not restrict the device-node mode for $path." >&2
    return 1
  fi
}
# A queued replay must not touch a replacement DRM or numbered node. A
# mismatch is not restricted: the pathname now belongs to another device.
node_policy_drm_recheck() {
  local path=$1 drm_bdf=${saved_node_drm_bdfs[$1]:-}
  if [ -n "$drm_bdf" ] && ! node_policy_drm_matches "$path" "$drm_bdf"; then
    echo "Could not restore the device-node policy for $path: the DRM device changed." >&2
    return 1
  fi
  if ! node_policy_pci_matches "$path"; then
    echo "Could not restore the device-node policy for $path: the PCI device changed." >&2
    return 1
  fi
  node_policy_minor_owner_matches "$path" || return 1
  return 0
}
# The node's caller has verified its binding and, for a node that differed
# from the snapshot, locked it to mode 0000 already. Reproduce the recorded
# ownership, extended ACL (or its absence) and mode, rechecking the DRM
# binding and live numbered-node owner before each ownership or mode change,
# then verify the result. A failed mode restore re-locks the node instead of
# assuming it kept that earlier restriction.
restore_node_policy() {
  local path=$1 policy=${saved_node_policies[$1]} uid gid mode
  local acl_state=${saved_node_acl_states[$1]:-none} acl_file=${saved_node_acl_files[$1]:-}
  local acl_status=0
  IFS=: read -r uid gid mode <<<"$policy"
  if ! node_policy_pci_matches "$path"; then
    echo "Could not restore the device-node policy for $path: the PCI device changed." >&2
    return 1
  fi
  node_policy_drm_recheck "$path" || return 1
  case "$acl_state" in
    unavailable)
      echo "Could not restore the device-node ACL for $path: no ACL tooling was available before teardown." >&2
      return 1 ;;
    saved)
      if ! command -v setfacl >/dev/null 2>&1; then
        echo "Could not restore the device-node ACL for $path: setfacl is unavailable." >&2
        return 1
      fi ;;
    none)
      node_policy_path_has_extended_acl "$path"
      acl_status=$?
      if [ "$acl_status" -eq 0 ]; then
        if ! command -v setfacl >/dev/null 2>&1; then
          echo "Could not restore the device-node ACL for $path: unexpected extended ACL and setfacl is unavailable." >&2
          return 1
        fi
        node_policy_drm_recheck "$path" || return 1
        if ! sudo setfacl -b -- "$path"; then
          echo "Could not restore the device-node ACL for $path." >&2
          return 1
        fi
      elif [ "$acl_status" -eq 2 ]; then
        echo "Could not restore the device-node ACL for $path." >&2
        return 1
      fi ;;
  esac
  node_policy_drm_recheck "$path" || return 1
  if ! sudo chown --no-dereference "${uid}:${gid}" -- "$path"; then
    echo "Could not restore the device-node ownership for $path." >&2
    return 1
  fi
  if [ "$acl_state" = saved ]; then
    node_policy_drm_recheck "$path" || return 1
    if ! sudo setfacl --set-file="$acl_file" -- "$path"; then
      echo "Could not restore the device-node ACL for $path." >&2
      node_policy_relock "$path" || true
      return 1
    fi
  fi
  node_policy_drm_recheck "$path" || return 1
  if ! sudo chmod "$mode" -- "$path"; then
    echo "Could not restore the device-node mode for $path." >&2
    node_policy_relock "$path" || true
    return 1
  fi
  verify_node_policy "$path"
}
# A recreated node's saved policy may only be replayed while its guarded PCI
# binding is still the snapshotted one or the verified rollback binding.
node_policy_guard_verified() {
  local guard=$1
  binding_matches_snapshot "$guard" && return 0
  [ -n "${verified_bindings[$guard]:-}" ] &&
    binding_matches_identity "$guard" "${verified_bindings[$guard]}"
}
# A retained policy belongs to the PCI address and device attributes it was
# captured from; the driver-link inode changes when rollback rebinds the same
# device, so the PCI identity is what must survive across retries. A different
# device at the same address keeps its own policy.
node_policy_pci_matches() {
  local path=$1 bdf=${saved_node_pci_bdfs[$path]:-} identity=${saved_node_pci_identities[$path]:-}
  [ -n "$bdf" ] || return 0
  [ -n "$identity" ] || return 1
  [ "$(pci_device_identity "$bdf" 2>/dev/null)" = "$identity" ]
}
node_policy_is_alias_path() {
  local path=$1 alias
  [ -n "${saved_alias_sources[${path##*/}]:-}" ] && return 0
  for alias in "${aliases[@]}"; do
    [ "$path" = "/dev/$alias" ] && return 0
  done
  return 1
}
# The early pass runs right after nodes are recreated, before saved aliases
# are republished, and skips alias paths and nodes that do not exist yet. The
# final pass covers every recorded node and verifies it. Every path that
# differs from the snapshot is locked to mode 0000 before any policy is
# applied, so a failed or interrupted replay leaves it restricted.
restore_node_policies() {
  local mode=${1:-final} only_bdf=${2:-} ok=1 path guard drm_bdf
  local -a restore_paths=()
  for path in "${!saved_node_policies[@]}"; do
    if [ -n "$only_bdf" ] && [ "${saved_node_pci_bdfs[$path]:-}" != "$only_bdf" ]; then
      continue
    fi
    if [ "$mode" = early ] && node_policy_is_alias_path "$path"; then
      continue
    fi
    if [ ! -e "$path" ] && [ ! -L "$path" ]; then
      if [ "$mode" = early ]; then
        continue
      fi
      echo "Could not restore the device-node policy for $path: the device node is missing." >&2
      ok=0
      continue
    fi
    if ! node_policy_pci_matches "$path"; then
      echo "Could not restore the device-node policy for $path: the PCI device changed." >&2
      ok=0
      continue
    fi
    guard=${saved_node_guards[$path]:-}
    if [ -n "$guard" ]; then
      if [ -n "${layout_changed[$guard]:-}" ] ||
         ! pci_device_matches_snapshot "${guard##*/}"; then
        continue
      fi
      if [ "${guard##*/}" != "${saved_node_pci_bdfs[$path]:-}" ]; then
        echo "Could not restore the device-node policy for $path: its guard no longer matches the captured PCI device." >&2
        ok=0
        continue
      fi
      if ! node_policy_guard_verified "$guard"; then
        node_policy_relock "$path" || true
        echo "Could not restore the device-node policy for $path: the PCI binding at ${guard##*/} is unverified." >&2
        ok=0
        continue
      fi
    fi
    drm_bdf=${saved_node_drm_bdfs[$path]:-}
    if [ -n "$drm_bdf" ] && ! node_policy_drm_matches "$path" "$drm_bdf"; then
      echo "Could not restore the device-node policy for $path: the DRM device changed." >&2
      ok=0
      continue
    fi
    if verify_node_policy "$path" 2>/dev/null; then
      continue
    fi
    if ! node_policy_relock "$path"; then
      ok=0
      continue
    fi
    restore_paths+=("$path")
  done
  for path in "${restore_paths[@]}"; do
    if ! restore_node_policy "$path"; then
      ok=0
    fi
  done
  [ "$ok" = 1 ]
}
verify_node_policies() {
  local ok=1 path guard
  for path in "${!saved_node_policies[@]}"; do
    guard=${saved_node_guards[$path]:-}
    if [ -n "$guard" ] && [ -n "${layout_changed[$guard]:-}" ]; then
      continue
    fi
    if ! verify_node_policy "$path"; then
      ok=0
    fi
  done
  [ "$ok" = 1 ]
}
snapshot_module_args() {
  local module=$1 param value
  for param in "/sys/module/$module/parameters/"*; do
    [ -e "$param" ] || continue
    # Keep the sysfs line ending through command substitution so we can
    # distinguish it from a newline in the parameter itself.
    if ! value=$(sudo cat "$param" && printf '.'); then
      echo "ABORT: could not read $module parameter ${param##*/} for rollback." >&2
      return 1
    fi
    value=${value%.}
    value=${value%$'\n'}
    if [[ "$value" == *$'\n'* || "$value" == *'"'* ]]; then
      echo "ABORT: could not represent $module parameter ${param##*/} for rollback." >&2
      return 1
    fi
    # insmod joins argv into the kernel's parameter string.
    if [[ "$value" == *[[:space:]]* ]]; then
      value=\"$value\"
    fi
    saved_module_args[$module]+="${param##*/}=$value"$'\n'
  done
}
module_build_id_matches() (
  local image=$1 loaded_note=$2 scratch
  scratch=$(mktemp -d) || return 1
  trap 'rm -rf -- "$scratch"' EXIT
  case "$image" in
    *.gz) gzip -dc -- "$image" ;;
    *.xz)
      if ! command -v xz >/dev/null; then
        echo "Cannot verify rollback image $image: the xz executable is missing." >&2
        return 1
      fi
      xz -dc -- "$image" ;;
    *.zst) zstd -dc -- "$image" ;;
    *) cat -- "$image" ;;
  esac > "$scratch/module" || return 1
  # An appended signature is verified separately from module policy and the ELF.
  # A malformed signature can prevent loading even under a permissive policy.
  tail -c 28 -- "$scratch/module" > "$scratch/module-tail" || return 1
  if printf '~Module signature appended~\n' | cmp -s - "$scratch/module-tail"; then
    echo "Cannot verify rollback image $image: the kernel must validate its appended signature. Leaving the module loaded." >&2
    return 1
  fi
  objcopy --dump-section ".note.gnu.build-id=$scratch/build-id" \
    "$scratch/module" /dev/null 2>/dev/null &&
    [ -s "$scratch/build-id" ] && cmp -s "$loaded_note" "$scratch/build-id"
)
rollback_signature_policy() {
  if grep -qx Y /sys/module/module/parameters/sig_enforce 2>/dev/null ||
     grep -Eq '\[(integrity|confidentiality)\]' /sys/kernel/security/lockdown 2>/dev/null; then
    printf '%s\n' enforced
  elif grep -qx N /sys/module/module/parameters/sig_enforce 2>/dev/null &&
       grep -Fq '[none]' /sys/kernel/security/lockdown 2>/dev/null; then
    printf '%s\n' permissive
  else
    printf '%s\n' unknown
  fi
}
matching_module_image() {
  local module=$1 image saved loaded_note
  image=$(modinfo -n "$module" 2>/dev/null) || return 1
  [ -f "$image" ] && [ -r "$image" ] || return 1
  # The loaded build ID identifies the ELF, while the signature is appended.
  # Checking the signer name cannot establish the running kernel's trust.
  case "$(rollback_signature_policy)" in
    enforced)
      echo "Cannot verify rollback image $image against the running kernel's module signature policy. Leaving $module loaded." >&2
      return 1 ;;
    unknown)
      echo "Cannot verify rollback image $image: module signature or lockdown policy is unreadable. Leaving $module loaded." >&2
      echo "Make the running kernel's policy readable (including securityfs lockdown status), or use a maintenance boot with $module unloaded." >&2
      return 1 ;;
  esac
  loaded_note="/sys/module/$module/notes/.note.gnu.build-id"
  if [ ! -r "$loaded_note" ]; then
    echo "Cannot verify loaded $module: no readable build ID is available for rollback." >&2
    return 1
  fi
  case "$image" in
    *.ko.gz|*.ko.xz|*.ko.zst) saved="$rollback_dir/$module.ko.${image##*.}" ;;
    *) saved="$rollback_dir/$module.ko" ;;
  esac
  cp -- "$image" "$saved" || return 1
  module_build_id_matches "$saved" "$loaded_note" || return 1
  printf '%s\n' "$saved"
}
reload_module() {
  local module=$1 image=$2
  local args=()
  if [ -n "${saved_module_args[$module]:-}" ]; then
    mapfile -t args < <(printf '%s' "${saved_module_args[$module]}")
  fi
  sudo insmod "$image" "${args[@]}"
}
# With default module parameters the driver creates recovery device nodes with
# mode 0666. Force root-only devtmpfs creation while saved policy restoration
# is pending, then restore the module's configured initial mode once recovery
# has been verified.
restrict_recovery_device_creation() {
  local param=/sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode current
  [ -e "$param" ] || return 0
  if ! current=$(cat "$param" 2>/dev/null) || [ -z "$current" ]; then
    echo "WARNING: could not read $param before recovery; relying on the temporary recovery udev rule." >&2
    return 1
  fi
  if [ "$current" = 0 ]; then
    return 0
  fi
  if [ "$recovery_device_mode_changed" = 0 ]; then
    recovery_device_mode_original=$current
  fi
  if ! printf '0\n' | sudo tee "$param" >/dev/null 2>&1; then
    echo "WARNING: could not force NVreg_DeviceFileMode=0 before recovery; relying on the temporary recovery udev rule and immediate relock." >&2
    return 1
  fi
  recovery_device_mode_changed=1
}
restore_recovery_device_creation() {
  local param=/sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode
  [ "$recovery_device_mode_changed" = 1 ] || return 0
  recovery_device_mode_changed=0
  if ! printf '%s\n' "$recovery_device_mode_original" | sudo tee "$param" >/dev/null 2>&1; then
    echo "WARNING: could not restore NVreg_DeviceFileMode at $param; newly created nodes remain root-only until the module reloads." >&2
    return 1
  fi
}
restore_gpu_binding() {
  local dev=$1 minor=$2 bdf=${1##*/} driver=${1%/*}
  local attempt attempts=5 next_minor actual_minor verified_binding after_binding
  bind_issued=0
  # Legacy PF probe can be rejected while deferred teardown drains.
  for ((attempt=1; attempt<=attempts; attempt++)); do
    if [ -e "$dev" ]; then
      echo "Could not verify the new binding for $bdf. It may be draining." >&2
      return 2
    fi
    if [ -L "/sys/bus/pci/devices/$bdf/driver" ]; then
      echo "Could not restore $bdf: another PCI driver is bound." >&2
      return 1
    fi
    # The PCI core binds by address: a replacement device at the same address
    # must never receive this snapshot's bind or saved minor.
    if ! pci_device_matches_snapshot "$bdf"; then
      echo "PCI device at $bdf changed since the rollback snapshot. Not binding it." >&2
      return 3
    fi
    if ! next_minor=$(next_gpu_minor) || [ "$next_minor" != "$minor" ]; then
      echo "Leaving $bdf unbound: its original GPU minor $minor is not the next free minor." >&2
      return 1
    fi
    # Record the bind write separately from its verification: the kernel can
    # bind the device and queue a udev add event even when the write reports
    # failure or the following identity/minor check rejects it. Arm the EXIT
    # re-lock immediately before the write, not before attempting recovery.
    node_policy_recovered_binding=1
    recovered_node_policy_bdfs[$bdf]=1
    bind_issued=1
    # Prevent new opens before the saved policy is restored: keep devtmpfs
    # creation root-only and install the restrictive udev rule before the
    # bind can publish GPU nodes.
    restrict_recovery_device_creation || true
    if ! withhold_node_widening_udev_rule; then
      echo "WARNING: could not install the temporary recovery udev rule before binding $bdf." >&2
    fi
    if printf '%s\n' "$bdf" | sudo tee "$driver/bind" >/dev/null; then
      if [ ! -e "$dev" ]; then
        echo "Could not restore $bdf: PCI bind returned success but the device is no longer bound." >&2
        return 1
      fi
      break
    fi
    if [ -e "$dev" ]; then
      echo "Could not verify the new binding for $bdf. It may be draining." >&2
      return 2
    fi
    if ((attempt < attempts)); then
      sleep 1
    fi
  done
  if [ ! -e "$dev" ]; then
    echo "Could not restore $bdf. Check its driver binding before restarting workloads." >&2
    return 1
  fi
  # Accept the saved minor and alias layout only while the snapshotted device
  # is still behind the new binding. The new binding link identifies this
  # rebound instance for alias publication and the final native-node check.
  if ! verified_binding=$(binding_identity "$dev"); then
    echo "Could not identify the restored PCI binding for $bdf." >&2
    return 3
  fi
  if ! pci_device_matches_snapshot "$bdf"; then
    echo "PCI device at $bdf changed since the rollback snapshot while binding it. Not restoring its saved minor or alias layout." >&2
    return 3
  fi
  if ! actual_minor=$(registered_minor "$bdf" 2>/dev/null); then
    echo "PCI bind completed for $bdf, but its RMAPI GPU minor could not be verified." >&2
    echo "Check the kernel log for the registration error before retrying installation." >&2
    echo "After correcting the error, close GPU clients, then unbind and rebind $bdf on nvidia_rs." >&2
    echo "For GP107, write 1 to $dev/prepare_remove and proceed with unbind only if that write succeeds." >&2
    return 1
  fi
  if [ "$actual_minor" != "$minor" ]; then
    echo "PCI bind assigned GPU minor $actual_minor to $bdf, expected $minor. Check the bindings before restarting workloads." >&2
    return 1
  fi
  if ! after_binding=$(binding_identity "$dev") || [ "$after_binding" != "$verified_binding" ]; then
    echo "PCI binding at $bdf changed while verifying it. Not restoring its saved minor or alias layout." >&2
    return 3
  fi
  verified_bindings[$dev]=$verified_binding
  echo "Rebound device $bdf." >&2
}
# prepare_remove logs this when a stopped GP107 runtime is quarantined.
# nv_rs_gpu_owner_remove logs the same phrase when retirement fails.
# A drain or a busy stop does not, and installation can be retried.
driver_reports_reboot_required() {
  local bdf=$1 log line read=0
  if log=$(sudo journalctl -k -o cat --no-pager 2>/dev/null); then
    read=1
  fi
  if [ -z "$log" ]; then
    if log=$(sudo dmesg 2>/dev/null); then
      read=1
    fi
  fi
  if [ "$read" != 1 ]; then
    return 2
  fi
  while IFS= read -r line; do
    case "$line" in
      *"$bdf"*"reboot required before reuse or unload"*) return 0 ;;
    esac
  done <<<"$log"
  return 1
}
# udev applies node creation policy asynchronously after a bind. Wait for the
# restored nodes' add events before replaying their saved policy, so a rule
# such as MODE="0666" on nvidia-rs-rmapi-gpu* cannot widen a node after replay.
settle_restored_node_udev() {
  if ! sudo udevadm settle --timeout=30; then
    udev_settle_failed=1
    echo "Could not wait for udev to process the restored device nodes." >&2
    return 1
  fi
  udev_settle_failed=0
}
restore_prepared_devices() {
  local i dev bdf alias alias_dev name loaded minor mounted_alias expected_vfs actual_vfs
  local snap_dev snap_bdf
  local nodes_ok=1 restore_drm=0 have_registered_gpu=0 bind_status unverified_binding=0
  local layout_conflict=0 restored_binding_any=0 bind_issued_any=0 udev_settled=1
  local alias_publication_succeeded=0
  local aliases_to_restore=() devices_to_restore=("${prepared[@]}")
  local alias_pins=() alias_bind_args=() pin
  local -A restore_by_minor=() draining_prepared=() layout_changed=()
  if ! loaded=$(lsmod); then
    echo "Could not check which modules remain loaded. Verify driver state before restarting workloads." >&2
    return
  fi
  # The core may already be gone if a signal arrived just after rmmod.
  if [ "$core_removal_pending" = "1" ] && ! grep -q '^nvidia_rs ' <<<"$loaded"; then
    node_policy_commit=1
    return
  fi
  if [ -n "$preparing" ]; then
    local prepare_state=0
    driver_reports_reboot_required "${preparing##*/}" || prepare_state=$?
    if [ "$prepare_state" = 0 ]; then
      echo "Could not confirm removal preparation for $preparing. The driver reports that a reboot is required before binding this GPU again or unloading the module." >&2
      if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ]; then
        echo "Leave nvidia-persistenced stopped until the reboot; afterwards run 'sudo systemctl start nvidia-persistenced' if it is not active." >&2
      fi
    elif [ "$prepare_state" = 2 ]; then
      echo "Could not confirm removal preparation for $preparing: the kernel log is unreadable, so the driver's retirement state is unknown." >&2
      echo "Check the kernel log for a quarantine message: if retirement failed, reboot before binding this GPU again or unloading the module; otherwise close GPU clients and retry installation." >&2
      if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ]; then
        echo "Keep nvidia-persistenced stopped while removal preparation is unknown; start it only after the reboot or a successful retry." >&2
      fi
    else
      echo "Could not confirm removal preparation for $preparing. It may be draining; retry installation." >&2
      if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ]; then
        echo "Keep nvidia-persistenced stopped while removal preparation is unconfirmed." >&2
        echo "Start nvidia-persistenced and verify it is active after a successful retry." >&2
      fi
    fi
    nodes_ok=0
  fi
  # The saved minor, alias and VF layout belongs to the snapshotted binding
  # and PCI device. If a different binding or device is now present at a
  # snapshotted address, fail closed instead of rebinding or restoring that
  # layout over it.
  for snap_dev in "${!saved_bindings[@]}"; do
    snap_bdf=${snap_dev##*/}
    if [ -e "$snap_dev" ]; then
      if ! binding_matches_snapshot "$snap_dev" ||
         ! pci_device_matches_snapshot "$snap_bdf"; then
        layout_changed[$snap_dev]=1
        layout_conflict=1
        echo "PCI binding at $snap_bdf changed since the rollback snapshot. Not restoring its saved minor or alias layout." >&2
        nodes_ok=0
      fi
    elif ! pci_device_matches_snapshot "$snap_bdf"; then
      layout_changed[$snap_dev]=1
      layout_conflict=1
      echo "PCI device at $snap_bdf changed since the rollback snapshot. Not rebinding it with its saved minor or alias layout." >&2
      nodes_ok=0
    fi
  done
  # The previous core driver is still registered. Reload removed companion
  # modules in dependency order before restoring the prepared devices.
  for ((i=${#module_unload_attempts[@]}-1; i>=0; i--)); do
    name=${module_unload_attempts[i]}
    grep -q "^$name " <<<"$loaded" && continue
    if [ "$name" = nvidia_rs_drm ]; then
      restore_drm=1
    else
      # A companion reload can recreate shared device nodes with the driver's
      # default creation policy before restore_gpu_binding installs the
      # recovery controls. Force root-only creation and install the shared-node
      # udev lock first, and refuse the reload if either control cannot be
      # established; retain both until the saved policy is restored.
      if ! restrict_recovery_device_creation; then
        echo "Could not restrict device-node creation before reloading $name while restoring the old driver." >&2
        nodes_ok=0
        continue
      fi
      if ! withhold_node_widening_udev_rule; then
        echo "Could not lock shared device nodes with the temporary recovery udev rule before reloading $name while restoring the old driver." >&2
        nodes_ok=0
        continue
      fi
      if ! reload_module "$name" "${replacement_images[$name]}"; then
        echo "Could not reload $name while restoring the old driver." >&2
        nodes_ok=0
      fi
    fi
  done
  for dev in "${legacy_unbind_attempts[@]}"; do
    if [ ! -e "$dev" ]; then
      devices_to_restore+=("$dev")
    fi
  done
  for dev in "${devices_to_restore[@]}"; do
    if [ -n "${layout_changed[$dev]:-}" ]; then
      continue
    fi
    minor=${saved_minors[$dev]:-}
    if [ -z "$minor" ]; then
      echo "Could not restore ${dev##*/}: its original GPU minor is unknown." >&2
      nodes_ok=0
      continue
    fi
    if [ -n "${restore_by_minor[$minor]:-}" ]; then
      echo "Could not establish a unique original GPU for minor $minor. Leaving rollback incomplete." >&2
      restore_by_minor=()
      nodes_ok=0
      break
    fi
    restore_by_minor[$minor]=$dev
  done
  for dev in "${prepared[@]}"; do
    [ ! -e "$dev" ] || draining_prepared[$dev]=1
  done
  # The old driver assigns the lowest free minor on each bind. Restore that
  # order and avoid assigning a missing or failed GPU's minor to another GPU.
  while IFS= read -r minor; do
    [ -n "$minor" ] || continue
    dev=${restore_by_minor[$minor]}
    if [ -e "$dev" ]; then
      # A preparation result applies to one binding, not to a PCI address.
      draining_prepared[$dev]=1
      nodes_ok=0
      continue
    fi
    unset 'draining_prepared[$dev]'
    bind_status=0
    restore_gpu_binding "$dev" "$minor" || bind_status=$?
    if [ "${bind_issued:-0}" = 1 ]; then
      bind_issued_any=1
    fi
    if [ "$bind_status" = 0 ]; then
      restored_binding_any=1
    fi
    if [ "$bind_status" != 0 ]; then
      # Any bind write whose verification failed, not only a draining device,
      # stays out of alias publication and persistence startup.
      if [ "${bind_issued:-0}" = 1 ] || [ "$bind_status" = 2 ]; then
        unverified_binding=1
      fi
      if [ "$bind_status" = 3 ]; then
        layout_changed[$dev]=1
        layout_conflict=1
      fi
      nodes_ok=0
      break
    fi
  done < <(printf '%s\n' "${!restore_by_minor[@]}" | sort -n)
  # Restore the recorded node policy on the nodes the driver just recreated
  # before any further rollback work, even after an earlier rollback error.
  if ! restore_node_policies early; then
    nodes_ok=0
  fi
  for dev in "${!draining_prepared[@]}"; do
    [ -e "$dev" ] || continue
    echo "Prepared device ${dev##*/} remains bound or has a new binding. Its preparation could not be verified." >&2
    echo "The current binding may still be draining." >&2
    echo "Correct the rollback errors, stop GPU clients, and retry installation before using this device." >&2
    nodes_ok=0
  done
  # Report changes to a PF's VF count without altering surviving VFs.
  for dev in "${!saved_vf_counts[@]}"; do
    [ -z "${layout_changed[$dev]:-}" ] || continue
    expected_vfs=${saved_vf_counts[$dev]}
    if ! actual_vfs=$(cat "$dev/sriov_numvfs" 2>/dev/null) || [ "$actual_vfs" != "$expected_vfs" ]; then
      echo "Incomplete rollback for ${dev##*/}: expected $expected_vfs enabled VFs. Verify its binding and VF configuration; disable any remaining VFs and rerun." >&2
      nodes_ok=0
    fi
  done
  # Initializing DRM with an empty hardware inventory can publish a fallback
  # device with the same GPU ID the PCI probe will use.
  if [ "$restore_drm" = "1" ]; then
    for dev in "${bound[@]}"; do
      [ -e "$dev" ] || continue
      [ -z "${layout_changed[$dev]:-}" ] || continue
      minor=$(registered_minor "$dev" 2>/dev/null) || continue
      if [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]]; then
        have_registered_gpu=1
        break
      fi
    done
    if [ "$unverified_binding" = 1 ] || [ "$layout_conflict" = 1 ] ||
       { [ "${#saved_minors[@]}" -gt 0 ] && [ "$have_registered_gpu" = "0" ]; }; then
      echo "Leaving nvidia_rs_drm unloaded until a GPU binding is restored." >&2
      nodes_ok=0
    elif ! reload_module nvidia_rs_drm "${replacement_images[nvidia_rs_drm]}"; then
      echo "Could not reload nvidia_rs_drm while restoring the old driver." >&2
      nodes_ok=0
    fi
  fi
  # Direct insertion restores the saved module without pulling in another
  # PCI driver through modprobe dependency resolution.
  for ((i=${#stock_unload_attempts[@]}-1; i>=0; i--)); do
    grep -q "^${stock_unload_attempts[i]} " <<<"$loaded" && continue
    if [ -z "${stock_unload_images[i]}" ] ||
       ! reload_module "${stock_unload_attempts[i]}" "${stock_unload_images[i]}"; then
      echo "Could not reload ${stock_unload_attempts[i]} while restoring the old driver." >&2
      nodes_ok=0
    fi
  done
  # Companion modules can publish more nodes (DRM, capabilities); settle udev
  # first so a queued add event cannot widen a recreated node after the replay.
  if [ "$restored_binding_any" = 1 ] || [ "$bind_issued_any" = 1 ] ||
     [ "$restore_drm" = 1 ] || [ "${#stock_unload_attempts[@]}" -gt 0 ] ||
     [ "${#alias_restore_attempts[@]}" -gt 0 ]; then
    if ! settle_restored_node_udev; then
      echo "udev did not settle after companion reload; leaving nodes locked." >&2
      udev_settled=0
      node_policy_recovered_binding=1
      restrict_recovered_node_policies || true
      nodes_ok=0
    else
      udev_settled=1
    fi
  fi
  if [ "$udev_settled" = "1" ] && ! restore_node_policies early; then
    nodes_ok=0
  fi
  for alias in "${alias_restore_attempts[@]}"; do
    bdf=${alias_bdfs[$alias]:-}
    alias_dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
    if [ -n "$bdf" ] && [ -n "${layout_changed[$alias_dev]:-}" ]; then
      echo "Leaving /dev/$alias unmounted: the PCI binding at $bdf changed since the rollback snapshot." >&2
      nodes_ok=0
      continue
    fi
    if [ -n "$bdf" ] && [ "$(registered_minor "$bdf" 2>/dev/null)" != "${alias#nvidia}" ]; then
      echo "Could not restore /dev/$alias: $bdf no longer has its original GPU minor." >&2
      nodes_ok=0
      continue
    fi
    if [ -n "$bdf" ] && ! pci_device_matches_snapshot "$bdf"; then
      echo "Leaving /dev/$alias unmounted: the PCI device at $bdf changed since the rollback snapshot." >&2
      nodes_ok=0
      continue
    fi
    if ! mounted_alias=$(sudo bash tools/bind_dev_nodes.sh --list-bound --only "$alias"); then
      echo "Could not verify the surviving mount at /dev/$alias. Rollback is incomplete." >&2
      nodes_ok=0
    elif [ -z "$mounted_alias" ]; then
      case "$alias" in
        nvidia[0-9]*)
          if [ -z "$bdf" ] || [ -z "${saved_pci_identities[$bdf]:-}" ]; then
            echo "Could not pin /dev/$alias to its verified PCI device. Rollback is incomplete." >&2
            nodes_ok=0
            continue
          fi
          if ! pin=$(gpu_alias_pin_spec "$alias"); then
            echo "Could not pin /dev/$alias: the PCI binding at $bdf changed since it was verified." >&2
            nodes_ok=0
            continue
          fi
          alias_pins+=("$pin") ;;
      esac
      aliases_to_restore+=("$alias")
    fi
  done
  if [ "${#aliases_to_restore[@]}" -ne 0 ]; then
    alias_bind_args=(--bind --only "${aliases_to_restore[@]}" --recover)
    for pin in "${alias_pins[@]}"; do
      alias_bind_args+=(--pin "$pin")
    done
    if [ "$unverified_binding" = 1 ]; then
      echo "Leaving device aliases unmounted until the PCI binding is verified." >&2
    elif ! sudo bash tools/bind_dev_nodes.sh "${alias_bind_args[@]}"; then
      echo "Could not restore the previous /dev/nvidia device aliases." >&2
      nodes_ok=0
    else
      alias_publication_succeeded=1
    fi
  fi
  # Alias publication can create native major-195 nodes or capability nodes;
  # wait for udev's add events for any rebound nodes, then replay and verify
  # every saved policy regardless of earlier rollback failures.
  if [ "$restored_binding_any" = 1 ] || [ "$bind_issued_any" = 1 ] ||
     [ "$node_policy_recovered_binding" = 1 ] ||
     [ "$alias_publication_succeeded" = 1 ]; then
    if ! settle_restored_node_udev; then
      nodes_ok=0
      udev_settled=0
      # The queued add event can still widen the recreated nodes: arm the EXIT
      # re-lock and fail closed without replaying the saved policy.
      node_policy_recovered_binding=1
      restrict_recovered_node_policies || true
    else
      udev_settled=1
    fi
  fi
  if [ "$udev_settled" = 1 ]; then
    # The final drain completed: no queued add event can widen the nodes any
    # more, so the EXIT re-lock is no longer needed before replaying policy.
    node_policy_recovered_binding=0
    if ! restore_node_policies; then
      nodes_ok=0
    fi
  fi
  # Re-verify every restored GPU binding, native node and DRM card. Called
  # after alias publication and again immediately before starting
  # nvidia-persistenced so a concurrent rebind cannot slip in between.
  restored_nodes_verified() {
    local ok=1 name bdf dev expected_binding native_node
    local alias path source minor alias_published
    for name in "${!native_bdfs[@]}"; do
      bdf=${native_bdfs[$name]}
      dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
      if [ -n "${layout_changed[$dev]:-}" ]; then
        ok=0
        continue
      fi
      if ! is_native_gpu_node "$name" || [ "$(registered_minor "$bdf" 2>/dev/null)" != "${name#nvidia}" ]; then
        echo "Could not verify /dev/$name: $bdf no longer has its original GPU minor or device node." >&2
        ok=0
      elif ! pci_device_matches_snapshot "$bdf"; then
        echo "Leaving /dev/$name unverified: the PCI device at $bdf changed since the rollback snapshot." >&2
        ok=0
      # The native open path selects the live GPU by minor, so the saved minor
      # is only safe while the binding that owns it is still the snapshotted or
      # verified one.
      elif ! expected_binding=$(expected_binding_identity "$dev") ||
           ! binding_matches_identity "$dev" "$expected_binding"; then
        echo "Leaving /dev/$name unverified: the PCI binding at $bdf changed since it was verified." >&2
        ok=0
      fi
    done
    for dev in "${!saved_bindings[@]}"; do
      bdf=${dev##*/}
      native_node=0
      for name in "${!native_bdfs[@]}"; do
        [ "${native_bdfs[$name]}" = "$bdf" ] && native_node=1
      done
      [ "$native_node" = 0 ] || continue
      if [ -n "${layout_changed[$dev]:-}" ]; then
        ok=0
        continue
      fi
      if ! expected_binding=$(expected_binding_identity "$dev") ||
         ! binding_matches_identity "$dev" "$expected_binding"; then
        echo "Leaving device nodes unverified: the PCI binding at $bdf changed since it was verified." >&2
        ok=0
      elif ! pci_device_matches_snapshot "$bdf"; then
        echo "Leaving device nodes unverified: the PCI device at $bdf changed since the rollback snapshot." >&2
        ok=0
      elif [ "$(registered_minor "$bdf" 2>/dev/null)" != "${saved_minors[$dev]:-}" ]; then
        echo "Leaving device nodes unverified: $bdf no longer has its original GPU minor." >&2
        ok=0
      fi
    done
    for alias in "${!saved_alias_sources[@]}"; do
      path=/dev/$alias
      source=${saved_alias_sources[$alias]}
      bdf=${saved_alias_bdfs[$alias]:-}
      if [ -n "$bdf" ]; then
        minor=${saved_alias_minors[$alias]}
        dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
        if [ -n "${layout_changed[$dev]:-}" ]; then
          echo "Leaving /dev/$alias unverified: the PCI binding at $bdf changed since the rollback snapshot." >&2
          ok=0
          continue
        fi
        if ! expected_binding=$(expected_binding_identity "$dev") ||
           ! binding_matches_identity "$dev" "$expected_binding"; then
          echo "Leaving /dev/$alias unverified: the PCI binding at $bdf changed since it was verified." >&2
          ok=0
          continue
        fi
        if ! pci_device_matches_snapshot "$bdf" ||
           [ "$(registered_minor "$bdf" 2>/dev/null || true)" != "$minor" ]; then
          echo "Leaving /dev/$alias unverified: $bdf no longer has its original GPU minor or PCI device." >&2
          ok=0
          continue
        fi
        if [ "$(pci_device_identity "$bdf" 2>/dev/null || true)" != "${saved_alias_pci_identities[$alias]}" ]; then
          echo "Leaving /dev/$alias unverified: the PCI device at $bdf changed since the rollback snapshot." >&2
          ok=0
          continue
        fi
      fi
      alias_published=0
      if node_policy_alias_is_native "$alias"; then
        alias_published=1
      elif [ -e "$source" ] && [ -e "$path" ] && [ "$path" -ef "$source" ]; then
        alias_published=1
      fi
      if [ "$alias_published" != 1 ]; then
        echo "Could not verify /dev/$alias: the saved alias was not republished from $source." >&2
        ok=0
      fi
    done
    for dev in "${!saved_drm_cards[@]}"; do
      [ -z "${layout_changed[$dev]:-}" ] || continue
      if ! has_drm_card "$dev"; then
        echo "Could not restore the DRM device for ${dev##*/}. Check the driver's registration log." >&2
        ok=0
      fi
    done
    [ "$ok" = 1 ]
  }
  if ! restored_nodes_verified; then
    nodes_ok=0
  fi
  if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ] && [ "$nodes_ok" = "1" ]; then
    if ! restored_nodes_verified; then
      nodes_ok=0
    fi
  fi
  # Commit the device-node policy recovery (retire the temporary recovery
  # lock rule and reload udev) before verifying it and handing GPU access
  # back to nvidia-persistenced. A failed finalization must leave the daemon
  # stopped and the restart obligation intact for a retry.
  if [ "$nodes_ok" = 1 ]; then
    if ! restore_node_widening_udev_rule; then
      nodes_ok=0
    fi
  fi
  if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ] && [ "$nodes_ok" = "1" ]; then
    if ! verify_node_policies; then
      nodes_ok=0
    fi
  fi
  if [ "$nodes_ok" = "1" ]; then
    restore_recovery_device_creation || true
  fi
  if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ] && [ "$nodes_ok" = "1" ]; then
    if ! sudo systemctl start nvidia-persistenced; then
      echo "Could not restart nvidia-persistenced after restoring the device nodes. Check systemctl status nvidia-persistenced." >&2
    else
      clear_persistenced_restart_obligation || true
    fi
  elif [ "$PERSISTENCED_WAS_ACTIVE" = "1" ]; then
    echo "Leaving nvidia-persistenced stopped until the device nodes are restored." >&2
  fi
  if [ "$nodes_ok" = 1 ]; then
    node_policy_recovered_binding=0
    node_policy_rollback_verified=1
  fi
}
if ! alias_list=$(sudo bash tools/bind_dev_nodes.sh --list-bound); then
  echo "ABORT: could not snapshot the /dev/nvidia device aliases." >&2
  exit 1
fi
aliases=()
if [ -n "$alias_list" ]; then
  mapfile -t aliases <<<"$alias_list"
fi
load_retained_node_policy_snapshot || exit 1
load_persistenced_restart_obligation || exit 1
# Seed the retained minor/identity associations before the bound-device loop
# overwrites them for currently bound devices; the native-node guard lookup
# and recovery both read these maps for unbound retained GPUs.
for bdf in "${!retained_binding_minors[@]}"; do
  dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
  saved_minors[$dev]=${retained_binding_minors[$bdf]}
  saved_pci_identities[$bdf]=${retained_binding_identities[$bdf]}
done
declare -A minor_devices=()
for dev in "${bound[@]}"; do
  [ -e "$dev" ] || continue
  if ! binding=$(binding_identity "$dev"); then
    echo "ABORT: could not identify the PCI binding for ${dev##*/}." >&2
    exit 1
  fi
  saved_bindings[$dev]=$binding
  if ! pci_identity=$(pci_device_identity "${dev##*/}"); then
    echo "ABORT: could not identify the PCI device for ${dev##*/}." >&2
    exit 1
  fi
  saved_pci_identities[${dev##*/}]=$pci_identity
  if ! minor=$(registered_minor "$dev" 2>/dev/null) || ! [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]]; then
    echo "ABORT: could not save the original GPU minor for ${dev##*/}." >&2
    exit 1
  fi
  if [ -n "${minor_devices[$minor]:-}" ]; then
    echo "ABORT: multiple bound GPUs claim minor $minor." >&2
    exit 1
  fi
  minor_devices[$minor]=$dev
  saved_minors[$dev]=$minor
  if [ -z "${retained_vf_counts[${dev##*/}]:-}" ] && [ -e "$dev/sriov_numvfs" ]; then
    if ! read -r num_vfs < "$dev/sriov_numvfs" || ! [[ "$num_vfs" =~ ^(0|[1-9][0-9]*)$ ]]; then
      echo "ABORT: could not save the enabled VF count for ${dev##*/}." >&2
      exit 1
    fi
    saved_vf_counts[$dev]=$num_vfs
  fi
  record_native_gpu_binding "${dev##*/}" "$minor"
done
# A retained binding whose original GPU is unbound is awaiting recovery, so
# its minor counts for the vacancy guard below; the retry still validates the
# retained layout before rebinding anything.
retained_pending_minors=()
add_retained_pending_minor() {
  local binding_bdf=$1 binding_minor=$2 binding_identity=$3 dev live
  dev=/sys/bus/pci/drivers/nvidia_rs/$binding_bdf
  [ -n "${saved_bindings[$dev]:-}" ] && return 0
  live=$(pci_device_identity "$binding_bdf" 2>/dev/null || true)
  if [ "$live" = "$binding_identity" ]; then
    retained_pending_minors[$binding_minor]=1
  fi
}
for bdf in "${!retained_binding_minors[@]}"; do
  add_retained_pending_minor "$bdf" "${retained_binding_minors[$bdf]}" \
    "${retained_binding_identities[$bdf]}"
done
for alias in "${!saved_alias_bdfs[@]}"; do
  bdf=${saved_alias_bdfs[$alias]}
  add_retained_pending_minor "$bdf" "${saved_alias_minors[$alias]}" \
    "${saved_alias_pci_identities[$alias]}"
done
expected_gpu_count=${#minor_devices[@]}
for minor in "${!retained_pending_minors[@]}"; do
  [ -n "${minor_devices[$minor]:-}" ] || expected_gpu_count=$((expected_gpu_count + 1))
done
# All bound devices may be detached, leaving a first-free allocator at minor 0.
for ((minor=0; minor<expected_gpu_count; minor++)); do
  if [ -z "${minor_devices[$minor]:-}" ] && [ -z "${retained_pending_minors[$minor]:-}" ]; then
    echo "ABORT: GPU minor $minor is vacant, so rollback cannot restore the original minor assignments." >&2
    exit 1
  fi
done
for alias in "${aliases[@]}"; do
  case "$alias" in
    nvidia[0-9]*)
      dev=${minor_devices[${alias#nvidia}]:-}
      if [ -z "$dev" ]; then
        echo "ABORT: could not verify the PCI device behind /dev/$alias." >&2
        exit 1
      fi
      alias_bdfs[$alias]=${dev##*/} ;;
  esac
done
# The snapshot ties each minor and alias association to the driver-link
# identity it was read from: preparation, detach and rollback must all see
# that same binding.
for dev in "${bound[@]}"; do
  [ -n "${saved_bindings[$dev]:-}" ] || continue
  if ! binding_matches_snapshot "$dev" || ! pci_device_matches_snapshot "${dev##*/}"; then
    echo "ABORT: PCI binding changed while saving the rollback snapshot for ${dev##*/}. Retry installation." >&2
    exit 1
  fi
done
# The alias preflight exercises the same pin/identity verification rollback
# uses, so a layout that cannot restore its saved aliases stops before any
# alias is removed.
alias_preflight_args=()
for alias in "${aliases[@]}"; do
  case "$alias" in
    nvidia[0-9]*)
      if ! pin=$(gpu_alias_pin_spec "$alias"); then
        echo "ABORT: could not pin /dev/$alias to its verified PCI device." >&2
        exit 1
      fi
      alias_preflight_args+=(--pin "$pin") ;;
  esac
done
if [ "${#aliases[@]}" -ne 0 ]; then
  if ! sudo bash tools/bind_dev_nodes.sh --check-bind --only "${aliases[@]}" \
       "${alias_preflight_args[@]}"; then
    echo "ABORT: could not verify rollback restoration of the mounted /dev/nvidia aliases." >&2
    exit 1
  fi
fi
stock_companions=(nvidia_drm nvidia_modeset nvidia_uvm)
if [ "$UNLOAD_STOCK" = "1" ]; then
  module_list=$(lsmod)
  for m in "${stock_companions[@]}"; do
    grep -q "^$m " <<<"$module_list" || continue
    if ! image=$(matching_module_image "$m"); then
      if grep -q '^nvidia_rs ' <<<"$module_list"; then
        echo "ABORT: no matching rollback image for loaded $m. Restore its module file or use UNLOAD_STOCK=0." >&2
        exit 1
      fi
      echo "WARN: no matching rollback image for loaded $m. Leaving it loaded; reboot to finish the driver switch." >&2
      continue
    fi
    snapshot_module_args "$m" || exit 1
    stock_images[$m]=$image
  done
fi
replacement_companions=(nvidia_rs_drm nvidia_rs_modeset nvidia_rs_peermem nvidia_rs_modeset_bridge nvidia_rs_uvm_bridge)
module_list=$(lsmod)
for m in "${replacement_companions[@]}"; do
  if grep -q "^$m " <<<"$module_list"; then
    if ! image=$(matching_module_image "$m"); then
      echo "ABORT: no matching rollback image for loaded $m. Restore its indexed module file or unload it before retrying." >&2
      exit 1
    fi
    replacement_images[$m]=$image
    snapshot_module_args "$m" || exit 1
  fi
done
if [ -n "${replacement_images[nvidia_rs_drm]:-}" ]; then
  for dev in "${bound[@]}"; do
    if has_drm_card "$dev"; then
      saved_drm_cards[$dev]=1
    fi
  done
fi
persistence_state=
persistence_state_ok=0
if command -v systemctl >/dev/null 2>&1; then
  if persistence_state=$(systemctl show -p ActiveState --value nvidia-persistenced); then
    persistence_state_ok=1
  fi
fi
# Persist a restart obligation loaded from a previous run before
# snapshot_node_policies can replace a retained legacy snapshot that carried
# the marker, so a failure or interrupt before the snapshot is committed
# still preserves the restart intent. Merely observing an active service
# creates no obligation: only the stop this run issues does.
record_persistenced_restart_obligation || exit 1
snapshot_node_policies || exit 1
restore_persistence_before_teardown() {
  [ "$PERSISTENCED_WAS_ACTIVE" = 1 ] || return 0
  local state
  if [ "$persistence_stop_returned" = 1 ] &&
     state=$(systemctl show -p ActiveState --value nvidia-persistenced 2>/dev/null); then
    case "$state" in
      active) return 0 ;;
      inactive|failed)
        if ! sudo systemctl start nvidia-persistenced; then
          echo "Could not restart nvidia-persistenced. Check systemctl status nvidia-persistenced." >&2
        else
          clear_persistenced_restart_obligation || true
        fi
        return ;;
    esac
  fi
  echo "nvidia-persistenced was active before installation." >&2
  echo "Wait for any stop job to finish, then check the service and restore it before retrying." >&2
}
sudo systemctl stop nvdriver-tune.service 2>/dev/null || true
if command -v systemctl >/dev/null 2>&1; then
  if [ "$persistence_state_ok" != 1 ]; then
    echo "ABORT: cannot read the nvidia-persistenced state before device teardown." >&2
    exit 1
  fi
  case "$persistence_state" in
    inactive|failed)
      if [ "$persistenced_restart_owed" = 1 ]; then
        # A previous run stopped nvidia-persistenced and left the restart owed
        # in the separate obligation record; keep it so verified recovery or a
        # successful install restarts the daemon.
        PERSISTENCED_WAS_ACTIVE=1
      fi ;;
    active)
      if [ "$UNLOAD_STOCK" = "0" ]; then
        # Coexistence mode leaves stock nvidia-persistenced running and never
        # stops it, so this run owns no restart obligation for it. Only an
        # obligation already owed by an earlier run still needs confirming
        # and clearing after recovery.
        if [ "$persistenced_restart_owed" = 1 ]; then
          PERSISTENCED_WAS_ACTIVE=1
        fi
      else
        # This run is about to stop the active daemon, so it owns the restart
        # obligation. Record it before issuing the stop so an interrupt after
        # the stop or during teardown still restores the service.
        persistenced_restart_owed=1
        record_persistenced_restart_obligation || exit 1
        persistence_stop_returned=0
        trap 'set +e; if rollback_pending_udev_policy; then ( set -e; restore_persistence_before_teardown; restrict_recovered_node_policies || true; clear_rollback_images ); else restrict_recovered_node_policies || true; fi; release_policy_lock' EXIT
        PERSISTENCED_WAS_ACTIVE=1
        if sudo timeout -k 5 30 systemctl stop nvidia-persistenced; then
          persistence_stop_returned=1
        fi
        if [ "$persistence_stop_returned" != 1 ] ||
           ! persistence_state=$(systemctl show -p ActiveState --value nvidia-persistenced) ||
           [[ "$persistence_state" != inactive && "$persistence_state" != failed ]]; then
          echo "ABORT: cannot confirm nvidia-persistenced stopped." >&2
          exit 1
        fi
      fi ;;
    *)
      echo "ABORT: nvidia-persistenced is in state '$persistence_state'. Wait for it to settle before retrying." >&2
      exit 1 ;;
  esac
fi
# An interrupted GP107 preparation can still own live DMA. Leave its binding
# intact for a subsequent retry.
trap 'set +e; if rollback_pending_udev_policy; then ( set -e; restore_prepared_devices; restrict_recovered_node_policies || true; clear_rollback_images ); else restrict_recovered_node_policies || true; fi; release_policy_lock' EXIT
# Recheck every snapshotted binding before any teardown: rollback restores the
# minor and alias layout recorded for these bindings.
for dev in "${bound[@]}"; do
  [ -n "${saved_bindings[$dev]:-}" ] || continue
  if ! binding_matches_snapshot "$dev" || ! pci_device_matches_snapshot "${dev##*/}"; then
    echo "ABORT: PCI binding changed since the rollback snapshot for ${dev##*/}. Retry installation." >&2
    exit 1
  fi
done
# From here on the nodes can be recreated; a failed rollback must keep the
# recorded node policy until recovery is verified.
node_policy_teardown_started=1
# Drop the aliases before preparing any GPU. Rollback may rebind a prepared
# device, and a surviving bind mount would still pin its old misc node.
for alias in "${aliases[@]}"; do
  alias_restore_attempts+=("$alias")
  if ! sudo umount "/dev/$alias"; then
    echo "ABORT: could not unmount /dev/$alias." >&2
    exit 1
  fi
done
for dev in "${bound[@]}"; do
  # The snapshot's minor and alias layout belongs to the binding identity it
  # was read from; never prepare a different binding after concurrent PCI
  # management.
  [ -n "${saved_bindings[$dev]:-}" ] || continue
  if ! binding_layout_matches_snapshot "$dev"; then
    echo "PCI binding changed since the rollback snapshot for ${dev##*/}. Retry installation." >&2
    exit 1
  fi
  prepare=$dev/prepare_remove
  [ -e "$prepare" ] || continue
  preparing=$dev
  printf '1\n' | sudo tee "$prepare" >/dev/null || exit 1
  prepared+=("$preparing")
  preparing=
  # Detach this GPU before preparing the next. Rollback can stop rebinding
  # after a failed probe, so later prepared GPUs must already be detached.
  bdf=${dev##*/}
  driver=${dev%/*}
  # The PCI core only receives the address: revalidate the snapshotted
  # binding, device and minor immediately before the unbind so a replacement
  # cannot be detached in its place.
  if ! binding_layout_matches_snapshot "$dev"; then
    echo "PCI binding changed after removal preparation for $bdf. A binding at this address may have received removal preparation and cannot start its runtime until it is unbound and rebound." >&2
    echo "Verify the affected binding, stop GPU clients, and complete its removal and rebind before restarting workloads." >&2
    exit 1
  fi
  validate_live_vf_count_before_unbind "$bdf" || exit 1
  if ! printf '%s\n' "$bdf" | sudo tee "$driver/unbind" >/dev/null || [ -e "$dev" ]; then
    echo "Could not unbind prepared device $bdf. Rolling back removal preparation." >&2
    exit 1
  fi
  if ! pci_device_matches_snapshot "$bdf"; then
    echo "ABORT: PCI device at $bdf changed while unbinding it. Retry installation." >&2
    exit 1
  fi
done
for dev in "${bound[@]}"; do
  [ -e "$dev" ] || continue
  [ ! -e "$dev/prepare_remove" ] || continue
  bdf=${dev##*/}
  # Rollback restores the saved minor and alias layout; never detach a
  # binding that replaced the snapshotted one. The PCI core only receives
  # the address, so revalidate the snapshotted binding, device and minor
  # immediately before this detach.
  if ! binding_layout_matches_snapshot "$dev"; then
    echo "ABORT: PCI binding changed since the rollback snapshot for $bdf. Retry installation." >&2
    exit 1
  fi
  validate_live_vf_count_before_unbind "$bdf" || exit 1
  # Record the detach intent before the address-based unbind: the kernel can
  # complete the detach before the write reports success, so a failed or
  # interrupted command must still queue the snapshotted device for a rollback
  # rebind (which verifies the PCI identity before binding).
  legacy_unbind_attempts+=("$dev")
  if ! printf '%s\n' "$bdf" | sudo tee "${dev%/*}/unbind" >/dev/null 2>&1; then
    echo "Could not detach $bdf. Retry installation." >&2
    exit 1
  fi
  if [ -e "$dev" ]; then
    echo "Could not detach $bdf: the device is still bound. Retry installation." >&2
    exit 1
  fi
  if ! pci_device_matches_snapshot "$bdf"; then
    echo "ABORT: PCI device at $bdf changed while detaching it. Retry installation." >&2
    exit 1
  fi
done
for dev in /sys/bus/pci/drivers/nvidia_rs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*; do
  [ -e "$dev" ] || continue
  [ -e "$dev/prepare_remove" ] || continue
  echo "A device requiring removal preparation is still bound at $dev. Retry installation." >&2
  exit 1
done
unload_stock_module() {
  local module=$1
  if sudo rmmod "$module" 2>/dev/null; then
    return 0
  fi
  if [ "$CONFIGURE_MODPROBE" = "1" ] && [ "$AUTOLOAD" = "1" ]; then
    echo "WARN: stock $module is still pinned; the modprobe blacklist will keep it out after reboot." >&2
  elif [ "$CONFIGURE_MODPROBE" = "1" ]; then
    echo "WARN: stock $module is still pinned; AUTOLOAD=0 writes no blacklist, so stock takes the card back on the next boot." >&2
  else
    echo "WARN: stock $module is still pinned; CONFIGURE_MODPROBE=0, so configure a modprobe blacklist separately to keep it out after reboot." >&2
  fi
  return 1
}
if [ "$UNLOAD_STOCK" = "1" ]; then
  # These consumers can hold the nvdriver bridge modules even when stock
  # nvidia is absent. Keep their previous unload order.
  for m in "${stock_companions[@]}"; do
    [ -n "${stock_images[$m]:-}" ] || continue
    stock_unload_attempts+=("$m")
    stock_unload_images+=("${stock_images[$m]}")
    unload_stock_module "$m" || true
  done
else
  echo "Keeping stock NVIDIA modules loaded (UNLOAD_STOCK=0 / side-by-side mode)."
fi
for m in "${replacement_companions[@]}" nvidia_rs; do
  # A short-circuiting grep can give lsmod SIGPIPE under pipefail.
  module_list=$(lsmod)
  if grep -q "^$m " <<<"$module_list"; then
    if [ "$m" = nvidia_rs ]; then
      core_removal_pending=1
      sudo rmmod "$m"
      node_policy_commit=1
      trap 'set +e; ( set -e; restrict_recovered_node_policies || true; clear_rollback_images ); release_policy_lock' EXIT
    else
      if [ -z "${replacement_images[$m]:-}" ]; then
        echo "ABORT: $m loaded after rollback preparation. Retry installation." >&2
        exit 1
      fi
      module_unload_attempts+=("$m")
      sudo rmmod "$m"
    fi
  fi
done
module_list=$(lsmod)
if grep -q '^nvidia_rs ' <<<"$module_list"; then
  echo "ABORT: nvidia_rs is still loaded (something holds /dev/nvidia*). Stop GPU users and rerun." >&2
  echo "       sudo fuser -v /dev/nvidia*" >&2
  exit 1
fi
node_policy_commit=1
clear_rollback_images
# Keep the policy lock released on exit, as acquire_policy_lock arranged.
trap release_policy_lock EXIT

# Leave the stock PCI driver loaded until the replacement driver is gone.
if [ "$UNLOAD_STOCK" = "1" ]; then
  module_list=$(lsmod)
  if grep -q '^nvidia ' <<<"$module_list"; then
    unload_stock_module nvidia || true
  fi
fi

# Old nvdriver module is now absent: do not restore obsolete aliases after
# a later installation/activation error. Retain the adopted new policy.
trap release_policy_lock EXIT
if [ -n "${NVDRIVER_UDEV_BACKUP:-}" ]; then
  nvdriver_finish_udev commit
fi

echo "== install =="
# GP107 packs are deterministic outputs of the authenticated 580.178.04
# source object. Check the entire pack, including when no manifest was staged.
firmware_pack_ready() {
  local pack=$1 name=${2:-${1##*/}} digest
  [ -f "$pack" ] && [ -s "$pack" ] || return 1
  case "$name" in
    gp107-acr.fw) digest=c2384e47382b3cd0ea79abdc48c555c1d737574057c04ab0cb317c98057aa5d8 ;;
    gp107-pmu.fw) digest=a5c3d2106e2391b9ba83e73968d5c8a11792b73313927d07658142893ea4de4a ;;
    gp107-nvenc.fw) digest=c51e497a669a31e97a96d69b0901418d6c9a3771f623a5af4281cbf69805eed8 ;;
    *) return 0 ;;
  esac
  printf '%s  %s\n' "$digest" "$pack" | sha256sum --check --status -
}
# Auto-extract packed pre-GSP firmware (GV100 / Maxwell / Pascal) from the local
# 580.178.04 nv-kernel.o_binary when present, so first-open bring-up works out of the box.
if [ "$EXTRACT_FIRMWARE" = "1" ] && [ -f tools/extract_gv100_firmware.py ]; then
  pre_gsp_dir=target/firmware/nvidia-rs/580.178.04
  pre_gsp_families=(gv100 gm20x gp100 gp10x gp104-runtime gp107-acr gp107-pmu gp107-nvenc)
  declare -A tried_objects=()
  for cand in \
    /usr/src/nvidia-srv-580.178.04/nvidia/nv-kernel.o_binary \
    /usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary \
    /usr/src/nvidia*/nvidia/nv-kernel.o_binary; do
    [ -r "$cand" ] && [ -z "${tried_objects[$cand]:-}" ] || continue
    tried_objects[$cand]=1
    staged=0
    for family in "${pre_gsp_families[@]}"; do
      if firmware_pack_ready "$pre_gsp_dir/$family.fw"; then
        staged=$((staged + 1))
      fi
    done
    [ "$staged" -lt "${#pre_gsp_families[@]}" ] || break
    if [ "$staged" -eq 0 ]; then
      echo "Extracting pre-GSP firmware (all) from $cand ..."
      if python3 tools/extract_gv100_firmware.py --rm-object "$cand" --family all; then
        continue
      elif [ "$?" = 3 ]; then
        # The extractor could not read or authenticate the source object.
        continue
      fi
      echo "WARN: bulk pre-GSP firmware extraction from $cand failed; retrying the missing packs." >&2
    fi
    for family in "${pre_gsp_families[@]}"; do
      firmware_pack_ready "$pre_gsp_dir/$family.fw" && continue
      case "$family" in
        gp107-*) selection=("--$family") ;;
        *) selection=(--family "$family") ;;
      esac
      echo "Extracting pre-GSP firmware ($family) from $cand ..."
      if python3 tools/extract_gv100_firmware.py --rm-object "$cand" "${selection[@]}"; then
        continue
      elif [ "$?" = 3 ]; then
        break
      fi
      echo "WARN: pre-GSP firmware extraction ($family) from $cand failed; continuing." >&2
    done
  done
fi
# Install any extracted ROM/firmware packs (tools/extract_gv100_firmware.py writes
# under target/firmware) so first-open PMU/SEC2 bring-up finds them.
optional_packs=()
if [ -d target/firmware/nvidia-rs ]; then
  for fw in target/firmware/nvidia-rs/*/*.fw; do
    [ -f "$fw" ] && [ -s "$fw" ] || continue
    case "${fw##*/}" in
      gp107-acr.fw|gp107-pmu.fw|gp107-nvenc.fw) optional_packs+=("$fw") ;;
      *)
        dest="/lib/firmware/${fw#target/firmware/}"
        sudo install -d -m 0755 "${dest%/*}"
        sudo install -m 0644 "$fw" "$dest" ;;
    esac
  done
fi
# Copy GSP firmware blobs into /lib/firmware/nvidia/<ver>/ if found under /usr/src/nvidia*
# and not already installed.
for fwdir in /usr/src/nvidia*/firmware; do
  [ -d "$fwdir" ] || continue
  for gsp in "$fwdir"/gsp_*.bin; do
    [ -r "$gsp" ] || continue
    ver=$(basename "$(dirname "$fwdir")" | sed -E 's/^nvidia(-srv)?-//')
    if [ -n "$ver" ] && [ ! -f "/lib/firmware/nvidia/$ver/$(basename "$gsp")" ]; then
      sudo install -d -m 0755 "/lib/firmware/nvidia/$ver"
      sudo install -m 0644 "$gsp" "/lib/firmware/nvidia/$ver/$(basename "$gsp")"
    fi
  done
done
# Warn early when a host has non-580 stock GSP firmware (e.g. 595/620) but lacks the
# 580.178.04 / 580.196.07 GSP-RM image its GPUs load by default (#501): gsp_tu10x.bin on
# Turing and GA100, gsp_ga10x.bin on every later GPU, none before Turing.
# install.sh also runs without the desktop tools. Match nv_rs_gsp_image_present
# in tools/desktop_release.sh, including GA100's 580.178.04-only Booters.
need_tu=0 need_ga=0 ga100=0
for d in /sys/bus/pci/devices/*; do
  [[ -r $d/vendor && -r $d/class && -r $d/device ]] || continue
  [[ $(<"$d/vendor") == 0x10de && $(<"$d/class") == 0x03* ]] || continue
  case $(<"$d/device") in
    0x20[89a-f]?) need_tu=1 ga100=1 ;;
    0x1[ef]??|0x2[01]??) need_tu=1 ;;
    0x2[2-9a-f]??|0x[3-9a-f]???) need_ga=1 ;;
  esac
done
for gsp in gsp_tu10x.bin gsp_ga10x.bin; do
  if [[ $gsp == gsp_tu10x.bin ]]; then
    (( need_tu )) || continue
  else
    (( need_ga )) || continue
  fi
  for store in /lib/firmware/nvidia /lib/firmware/nvdriver; do
    [[ -f $store/580.178.04/$gsp ]] && continue 2
    [[ $gsp == gsp_tu10x.bin && $ga100 == 1 ]] && continue
    [[ -f $store/580.196.07/$gsp ]] && continue 2
  done
  for other_gsp in /lib/firmware/nvidia/*/"$gsp"; do
    [[ -f $other_gsp ]] || continue
    echo "WARN: /lib/firmware/nvidia/580.178.04/$gsp not found (only found $other_gsp)." >&2
    echo "      Do NOT copy a 595/620 blob into 580.178.04/; extract the genuine 580.178.04 $gsp" >&2
    echo "      from NVIDIA-Linux-x86_64-580.178.04.run." >&2
    break
  done
done
# Detect NVIDIA userspace library version mismatch early to prevent black screens on reboot (#1473).
detect_nv_lib_version() {
  local base="$1" soname="$2" lib target cand ver
  # Prefer the active SONAME symlink target (e.g. libcuda.so.1 -> libcuda.so.580.178.04)
  # so coexisting versions resolve to whichever library is actually active.
  for lib in \
    "/usr/lib/x86_64-linux-gnu/$soname" \
    "/usr/lib64/$soname" \
    "/usr/lib/$soname"; do
    [ -e "$lib" ] || continue
    target=$(readlink -f "$lib" 2>/dev/null || true)
    cand=$(basename "${target:-$lib}")
    ver=${cand#*.so.}
    if [[ "$ver" =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]]; then
      printf '%s\n' "$ver"
      return 0
    fi
  done
  for lib in \
    /usr/lib/x86_64-linux-gnu/"${base}".so.*.* \
    /usr/lib64/"${base}".so.*.* \
    /usr/lib/"${base}".so.*.*; do
    [ -e "$lib" ] || continue
    cand=$(basename "$lib")
    ver=${cand#*.so.}
    if [[ "$ver" =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]]; then
      printf '%s\n' "$ver"
      return 0
    fi
  done
}
check_userspace_version_mismatch() {
  local cuda_ver="" glx_ver="" ver configured_ver="" major="" any_unsupported=0
  cuda_ver=$(detect_nv_lib_version libcuda libcuda.so.1 || true)
  glx_ver=$(detect_nv_lib_version libGLX_nvidia libGLX_nvidia.so.0 || true)
  if [ -z "$cuda_ver" ] && [ -z "$glx_ver" ]; then
    return 0
  fi
  if [ -n "$cuda_ver" ] && [ -n "$glx_ver" ] && [ "$cuda_ver" != "$glx_ver" ]; then
    echo "WARN: installed NVIDIA userspace libraries disagree: libcuda=$cuda_ver vs libGLX_nvidia=$glx_ver (#1473)." >&2
    echo "      Align both packages to the same supported version (580/615/620/621) before rebooting." >&2
  fi
  if [[ "$MODPROBE_ARGS" =~ driver_version=([^[:space:]]+) ]]; then
    configured_ver="${BASH_REMATCH[1]}"
  fi
  for ver in "$cuda_ver" "$glx_ver"; do
    [ -n "$ver" ] || continue
    major="${ver%%.*}"
    if [ "$major" != "580" ] && [ "$major" != "615" ] && [ "$major" != "620" ] && [ "$major" != "621" ]; then
      any_unsupported=1
      echo "WARN: installed NVIDIA userspace ($ver) is outside supported nvdriver profiles (580/615/620/621, #1473)." >&2
      echo "      Install matching 580.178.04 / 580.196.07 / 620.x userspace and pin it (e.g. apt-mark hold / pacman IgnorePkg)." >&2
    elif [ -n "$configured_ver" ] && [ "$configured_ver" != "auto" ] && [ "$configured_ver" != "$ver" ]; then
      echo "WARN: installed NVIDIA userspace ($ver) does not match configured driver_version=$configured_ver (#1473)." >&2
      echo "      A version mismatch can cause a black screen on reboot. Either pass" >&2
      echo "      MODPROBE_ARGS=\"driver_version=$ver ...\" or align/pin your NVIDIA userspace package." >&2
    fi
  done
  if [ "$any_unsupported" = "0" ]; then
    echo "Detected NVIDIA userspace libraries: libcuda=${cuda_ver:-none} libGLX_nvidia=${glx_ver:-none}"
  fi
}
check_userspace_version_mismatch

# The Linux firmware package supplies GP107's graphics initialization lists.
firmware_config=
for config in "/boot/config-$KREL" "/lib/modules/$KREL/build/.config" /proc/config.gz; do
  if [[ "$config" == /proc/config.gz && "$KREL" != "$RUNNING_KREL" ]]; then
    continue
  fi
  [ -r "$config" ] || continue
  if [[ "$config" == *.gz ]]; then
    firmware_config=$(gzip -dc -- "$config") || continue
  else
    firmware_config=$(<"$config") || continue
  fi
  break
done
firmware_roots=()
firmware_path_param=/sys/module/firmware_class/parameters/path
if [[ "$KREL" == "$RUNNING_KREL" && -r "$firmware_path_param" ]]; then
  firmware_path=$(<"$firmware_path_param")
  if [[ -n "$firmware_path" ]]; then
    firmware_roots+=("$firmware_path")
  fi
fi
firmware_roots+=("/lib/firmware/updates/$KREL" /lib/firmware/updates "/lib/firmware/$KREL" /lib/firmware)
usable_firmware_file() {
  [ -f "$1" ] && [ -s "$1" ] && [ -r "$1" ]
}
gr_rows_fit() {
  local size=$1 row_bytes=$2
  # The GP107 graphics loader accepts 1 to 4096 complete records.
  (( size >= row_bytes && size <= 4096 * row_bytes && size % row_bytes == 0 ))
}
compressed_gr_bytes() {
  local path=$1 limit=$2
  case "$path" in
    *.zst) timeout 5s zstd -dcq -M64MB -- "$path" ;;
    *.xz) timeout 5s xz -dc --memlimit-decompress=64MiB -- "$path" ;;
  esac 2>/dev/null | head -c "$limit" | wc -c
}
kernel_xz_firmware_issue() {
  local listing
  listing=$(LC_ALL=C XZ_DEFAULTS= XZ_OPT= timeout 5s xz --robot --list -vv -- "$1" 2>/dev/null) || {
    printf '%s\n' unknown
    return
  }
  awk -F '\t' -v bcj="$xz_bcj_filters" '
    $1 == "block" {
      if ($16 ~ /(^| )--delta([= ]|$)/) unsupported = 1
      else if ($16 !~ /^--lzma2(=[^ ]+)?$/) {
        count = split($16, filters, " ")
        if (count != 2 || filters[2] !~ /^--lzma2(=[^ ]+)?$/ ||
            index(bcj, " " filters[1] " ") == 0) unknown = 1
      }
    }
    $1 == "totals" { streams = $2; check = $7 }
    END {
      if (streams != 1) print "unknown"
      else if (check == "CRC64" || check == "SHA-256") print "unsupported XZ integrity check"
      else if (unsupported) print "unsupported XZ filter"
      else if (unknown || (check != "None" && check != "CRC32")) print "unknown"
    }' <<<"$listing"
}
xz_bcj_filters=" "
for filter in X86 POWERPC IA64 ARM ARMTHUMB ARM64 SPARC RISCV; do
  if grep -qx "CONFIG_XZ_DEC_$filter=y" <<<"$firmware_config"; then
    xz_bcj_filters+="--${filter,,} "
  fi
done
firmware_suffixes=("")
if grep -qx 'CONFIG_FW_LOADER_COMPRESS_ZSTD=y' <<<"$firmware_config"; then
  firmware_suffixes+=(.zst)
fi
if grep -Eqx 'CONFIG_FW_LOADER_COMPRESS(_XZ)?=y' <<<"$firmware_config" &&
   ! grep -q '^# CONFIG_FW_LOADER_COMPRESS_XZ is not set$' <<<"$firmware_config"; then
  firmware_suffixes+=(.xz)
fi
for dev in /sys/bus/pci/devices/*; do
  [ -r "$dev/vendor" ] && [ -r "$dev/device" ] || continue
  [ "$(<"$dev/vendor")" = "0x10de" ] || continue
  case "$(<"$dev/device")" in
    0x1c[89a-f][0-9a-f]) ;;
    *) continue ;;
  esac
  for asset in sw_nonctx.bin sw_ctx.bin sw_bundle_init.bin sw_method_init.bin; do
    selected=
    # The loader searches every root for plain files, then for Zstd, then XZ.
    for suffix in "${firmware_suffixes[@]}"; do
      for fwroot in "${firmware_roots[@]}"; do
        path="$fwroot/nvidia/gp107/gr/$asset$suffix"
        usable_firmware_file "$path" || continue
        if [ "$suffix" = .xz ]; then
          xz_issue=$(kernel_xz_firmware_issue "$path") || xz_issue=unknown
          case "$xz_issue" in
            unknown)
              echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset. Could not verify XZ decoder compatibility for $path." >&2
              continue 3 ;;
            "") ;;
            *)
              echo "WARN: Skipping $path: $xz_issue." >&2
              continue ;;
          esac
        fi
        selected=$path
        break 2
      done
    done
    if [ -n "$selected" ]; then
      row_bytes=8
      [[ "$asset" != sw_ctx.bin ]] || row_bytes=12
      limit=$((4096 * row_bytes + 1))
      if [ -z "$suffix" ]; then
        size=$(stat -Lc '%s' -- "$selected") || size=0
      elif ! size=$(compressed_gr_bytes "$selected" "$limit") && (( size < limit )); then
        echo "WARN: the target kernel supports $suffix firmware, but could not check the decoded contents of $selected." >&2
        continue
      fi
      if ! gr_rows_fit "$size" "$row_bytes"; then
        echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset with complete records. Selected file $selected has an invalid payload size." >&2
      fi
    else
      echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset in a format supported by the target kernel." >&2
      if [ -z "$firmware_config" ]; then
        echo "WARN: could not verify compressed firmware support for $KREL." >&2
      fi
    fi
  done
  break
done
sudo install -d -m 0755 "$INSTALL_DIR"
for ko in "${KO_FILES[@]}"; do
  sudo install -m 0644 "$ko" "$INSTALL_DIR/"
done
sudo depmod -a "$KREL"

# Module options are the same in both modes; only the file that carries them differs.
nvdriver_modprobe_options() {
  printf 'options nvidia_rs %s\n' "$MODPROBE_ARGS"
  if [ "$LOAD_DESKTOP_KMS" = "1" ] && [ "$HAS_DRM_KO" = "1" ]; then
    echo "options nvidia_rs_drm modeset=1"
  fi
}

if [ "$CONFIGURE_MODPROBE" = "1" ]; then
  echo "== configure modprobe & autoload (AUTOLOAD=$AUTOLOAD) =="
  if [ "$AUTOLOAD" = "1" ]; then
    {
      cat <<'EOF'
# Managed by nvdriver ./install.sh (set CONFIGURE_MODPROBE=0 to opt out)
blacklist nouveau
blacklist nvidia
blacklist nvidia_drm
blacklist nvidia_modeset
blacklist nvidia_uvm
install nvidia /bin/false
install nvidia_drm /bin/false
install nvidia_modeset /bin/false
install nvidia_uvm /bin/false
alias char-major-195-* nvidia_rs
EOF
      nvdriver_modprobe_options
    } | sudo tee /etc/modprobe.d/nvdriver.conf >/dev/null
    {
      echo "nvidia_rs"
      if [ "$LOAD_DESKTOP_KMS" = "1" ]; then
        if [ "$HAS_MODESET_KO" = "1" ]; then
          echo "nvidia_rs_modeset"
        fi
        if [ "$HAS_DRM_KO" = "1" ]; then
          echo "nvidia_rs_drm"
        fi
      fi
      if [ "$BUILD_BRIDGES" = "1" ]; then
        echo "nvidia_rs_uvm_bridge"
        echo "nvidia_rs_modeset_bridge"
      fi
    } | sudo tee /etc/modules-load.d/nvdriver.conf >/dev/null
    echo "note: stock nvidia is blacklisted and nvidia_rs loads at boot via /etc/modules-load.d/nvdriver.conf"
    echo "      if the initramfs contains nvidia or nouveau, rebuild it before rebooting so the blacklist applies early (Step 5 in docs/INSTALL.md)"
  else
    # Options only: no blacklist, no install override, no char-major-195 alias, so the
    # stock driver still loads at boot and takes the card back on a reboot. The autoload
    # entry goes first and the blacklist is dropped after it: an interrupted conversion
    # then boots with stock still blacklisted and nothing loading nvidia_rs, which leaves
    # the console to the firmware driver. The other order would drop the blacklist while
    # nvidia_rs still autoloads, so a reboot could put nvidia_rs_drm (fbdev=0) in front of
    # the stock driver trial mode is meant to bring back. Both files are read back below.
    if [ -e /etc/modules-load.d/nvdriver.conf ]; then
      sudo rm -f /etc/modules-load.d/nvdriver.conf
      echo "note: removed /etc/modules-load.d/nvdriver.conf so the next boot does not autoload nvidia_rs"
    fi
    {
      cat <<'EOF'
# Managed by nvdriver ./install.sh (AUTOLOAD=0: stock nvidia stays loadable on purpose)
EOF
      nvdriver_modprobe_options
    } | sudo tee /etc/modprobe.d/nvdriver.conf >/dev/null
    # A leftover autoload entry or a blacklist means the conversion stopped half-way, so
    # the next boot would not end the trial. Fail now and name the fix instead of leaving
    # a machine that silently ignores the fallback it was promised.
    if [ -e /etc/modules-load.d/nvdriver.conf ] ||
       grep -qE '^[[:space:]]*(blacklist[[:space:]]+nvidia|install[[:space:]]+nvidia[[:space:]])' /etc/modprobe.d/nvdriver.conf; then
      echo "ABORT: the trial configuration is only half applied (an nvdriver autoload entry or a stock nvidia blacklist is still in place). Rerun ./install.sh before rebooting." >&2
      exit 1
    fi
    echo "note: nvidia_rs loads in this run only, and stock nvidia comes back on the next boot; pass AUTOLOAD=1 to blacklist stock and autoload nvidia_rs at boot"
    echo "      this rewrites the live configuration only: if the initramfs still carries an earlier nvdriver blacklist, rebuild it before rebooting (Step 5 in docs/INSTALL.md)"
  fi
fi

if [ "$CONFIGURE_MODPROBE" != "1" ]; then
  echo "note: CONFIGURE_MODPROBE=0 leaves boot-time policy alone: nothing was written to or removed from /etc/modprobe.d or /etc/modules-load.d, so what loads or blacklists NVIDIA modules at boot is still yours to change"
fi

if [ "$CONFIGURE_UDEV" = "1" ] && [ "$PUBLISH_CHAR_ALIASES" != "0" ]; then
  echo "== configure udev permissions (real bind-mounted /dev/nvidia* nodes via systemd) =="
  # The later alias publication needs the same interrupt protection as
  # the early permission-only policy, even after the unload transaction.
  trap 'rc=$?; if [ -n "${NVDRIVER_UDEV_BACKUP:-}" ]; then nvdriver_finish_udev rollback || echo "WARN: policy rollback incomplete" >&2; fi; release_policy_lock; exit "$rc"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  nvdriver_configure_udev "$PUBLISH_CHAR_ALIASES" /etc/udev/rules.d/70-nvdriver.rules retain
  trap release_policy_lock EXIT
  nvdriver_finish_udev commit
fi

if [ "$BIND_DEV_NODES" = "1" ] && command -v systemctl >/dev/null 2>&1; then
  echo "== install boot-time /dev/nvidia* bind-mount service (Docker/CDI compatible) =="
  sudo install -m 0755 tools/bind_dev_nodes.sh /usr/local/sbin/nvdriver-bind-dev-nodes
  sudo install -m 0755 tools/nvdriver_gpu_minor.py /usr/local/sbin/nvdriver_gpu_minor.py
  sudo tee /etc/systemd/system/nvdriver-devnodes.service >/dev/null <<'EOF'
[Unit]
Description=Bind-mount nvidia_rs character devices onto /dev/nvidia*
After=systemd-modules-load.service systemd-udev-trigger.service
Before=docker.service containerd.service nvidia-cdi-refresh.service nvidia-persistenced.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStartPre=/bin/sh -c 'for i in $(seq 1 60); do [ -c /dev/nvidia-rs-rmapi-ctl ] && exit 0; sleep 1; done; exit 1'
ExecStart=/usr/local/sbin/nvdriver-bind-dev-nodes --bind
ExecStop=/usr/local/sbin/nvdriver-bind-dev-nodes --unbind

[Install]
WantedBy=multi-user.target
EOF
  sudo systemctl daemon-reload 2>/dev/null || true

  # If NVIDIA Container Toolkit's nvidia-cdi-refresh.service is present, ensure the
  # generated CDI spec includes a read-only /dev/char bind mount so NVML inside
  # containers can resolve misc-major nvidia_rs nodes (#159).
  if systemctl list-unit-files nvidia-cdi-refresh.service 2>/dev/null | grep -q nvidia-cdi-refresh; then
    if ! python3 -c 'import yaml' >/dev/null 2>&1; then
      echo "WARN: NVIDIA CDI integration requires PyYAML for python3. Install it and restart nvidia-cdi-refresh.service." >&2
    fi
    sudo install -m 0755 tools/patch_cdi.py /usr/local/sbin/nvdriver-cdi-patch
    sudo install -d -m 0755 /etc/systemd/system/nvidia-cdi-refresh.service.d
    sudo tee /etc/systemd/system/nvidia-cdi-refresh.service.d/10-nvdriver-dev-char.conf >/dev/null <<'EOF'
[Unit]
After=nvdriver-devnodes.service
[Service]
ExecStartPost=-/usr/local/sbin/nvdriver-cdi-patch /var/run/cdi/nvidia.yaml
EOF
    sudo systemctl daemon-reload 2>/dev/null || true
  fi
fi

# Whether the boot-time binder is armed follows one question: is nvidia_rs
# expected to load at boot? It is under AUTOLOAD=1, and it is on a host that
# manages module loading itself (CONFIGURE_MODPROBE=0), where disabling the
# binder would leave a driver that loads but no /dev/nvidia* nodes for the
# workloads that rely on them. Trial mode loads nvidia_rs for this boot only, so
# nothing would create the control node: the unit would wait 60 s, fail, and
# delay docker, containerd, CDI refresh and nvidia-persistenced that order
# themselves after it. This check runs outside the block above on purpose, so a
# rerun with BIND_DEV_NODES=0 disables a unit an earlier run installed.
if command -v systemctl >/dev/null 2>&1 && [ -e /etc/systemd/system/nvdriver-devnodes.service ]; then
  if [ "$BIND_DEV_NODES" = "1" ] && { [ "$AUTOLOAD" = "1" ] || [ "$CONFIGURE_MODPROBE" = "0" ]; }; then
    sudo systemctl enable nvdriver-devnodes.service 2>/dev/null || true
  else
    sudo systemctl disable nvdriver-devnodes.service 2>/dev/null || true
    if [ "$BIND_DEV_NODES" != "1" ]; then
      echo "note: nvdriver-devnodes.service is disabled (BIND_DEV_NODES=0: no /dev/nvidia* bind mounts at boot)"
    else
      echo "note: nvdriver-devnodes.service is installed but not enabled (AUTOLOAD=0: nvidia_rs does not autoload at boot)"
    fi
  fi
fi

if [ "$HAS_NVDRIVER_TUNE_BIN" = "1" ] && command -v systemctl >/dev/null 2>&1; then
  echo "== install automatic per-GPU calibrator & fault ratchet (nvdriver-tune.service) =="
  sudo install -m 0755 target/release/nvdriver-tune /usr/local/sbin/nvdriver-tune
  sudo tee /etc/systemd/system/nvdriver-tune.service >/dev/null <<'EOF'
[Unit]
Description=Per-GPU silicon calibrator, profile applier, and fault ratchet for nvidia_rs
ConditionPathIsDirectory=/sys/module/nvidia_rs/parameters
After=systemd-modules-load.service systemd-udev-trigger.service nvdriver-devnodes.service

[Service]
Type=simple
Nice=19
IOSchedulingClass=idle
EnvironmentFile=-/etc/default/nvdriver-tune
ExecStart=/usr/local/sbin/nvdriver-tune watch
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF
  sudo systemctl daemon-reload 2>/dev/null || true
fi
if [ "$AUTO_TUNE_EXPLICIT" = "1" ] || [ -e /etc/systemd/system/nvdriver-tune.service ] || [ -e /etc/default/nvdriver-tune ]; then
  # Under the policy lock, refresh inherited AUTO_TUNE from the saved policy when neither
  # AUTO_TUNE nor NVDRIVER_AUTO_TUNE was explicitly supplied, so a concurrent run's decision wins.
  if [ "$AUTO_TUNE_EXPLICIT" = "0" ] && [ -f /etc/default/nvdriver-tune ]; then
    if saved_auto_tune_disabled; then
      AUTO_TUNE=0
    else
      AUTO_TUNE=1
    fi
  fi
  # Always persist an explicit opt-out (even on a first install with no unit yet) so a later
  # plain reinstall preserves the operator's choice.
  if [ "$AUTO_TUNE_EXPLICIT" = "1" ] || [ ! -f /etc/default/nvdriver-tune ]; then
    sudo mkdir -p /etc/default
    if [ "$AUTO_TUNE" = "1" ]; then
      printf 'NVDRIVER_AUTO_TUNE=1\n' | sudo tee /etc/default/nvdriver-tune >/dev/null
    else
      printf 'NVDRIVER_AUTO_TUNE=0\n' | sudo tee /etc/default/nvdriver-tune >/dev/null
    fi
  fi
  if command -v systemctl >/dev/null 2>&1 && { [ -e /etc/systemd/system/nvdriver-tune.service ] || systemctl is-active --quiet nvdriver-tune.service 2>/dev/null; }; then
    if [ "$AUTO_TUNE" = "1" ] && { [ "$AUTOLOAD" = "1" ] || [ "$CONFIGURE_MODPROBE" = "0" ]; }; then
      sudo systemctl enable nvdriver-tune.service 2>/dev/null || true
    else
      if [ "$AUTO_TUNE" != "1" ]; then
        sudo systemctl stop nvdriver-tune.service 2>/dev/null || true
        if systemctl is-active --quiet nvdriver-tune.service 2>/dev/null; then
          echo "ABORT: failed to stop running nvdriver-tune.service under AUTO_TUNE=0; stop it before continuing." >&2
          exit 1
        fi
      fi
      if [ -e /etc/systemd/system/nvdriver-tune.service ]; then
        if sudo systemctl disable nvdriver-tune.service 2>/dev/null &&
           ! systemctl is-enabled --quiet nvdriver-tune.service 2>/dev/null; then
          if [ "$AUTO_TUNE" != "1" ]; then
            echo "note: nvdriver-tune.service is stopped and disabled (AUTO_TUNE=0)"
          else
            echo "note: nvdriver-tune.service is installed but not enabled (AUTOLOAD=0: trial boot)"
          fi
        elif [ "$AUTO_TUNE" != "1" ]; then
          echo "ABORT: failed to disable existing nvdriver-tune.service under AUTO_TUNE=0; stop and remove it before continuing." >&2
          exit 1
        else
          echo "WARN: failed to disable nvdriver-tune.service; check 'systemctl is-enabled nvdriver-tune.service'." >&2
        fi
      fi
    fi
  fi
fi

release_policy_lock

# Publish optional packs after the required firmware and module writes.
if [ "${#optional_packs[@]}" -ne 0 ]; then
  staged_dir=
  staged_owner=
  staged_pack_dir() {
    sudo /usr/bin/python3 - "$1" "$staged_dir" "$staged_owner" <<'PY_STAGE'
from pathlib import Path
import signal
import sys

operation, path, owner_name = sys.argv[1:]
directory = Path(path)
owner = directory.parent / owner_name
signals = {signal.SIGHUP, signal.SIGINT, signal.SIGTERM}
# Keep the directory and its ownership record together across signals.
signal.pthread_sigmask(signal.SIG_BLOCK, signals)
def directory_identity():
    info = directory.lstat()
    return Path(f"{info.st_dev}:{info.st_ino}")


if operation == "remove":
    if owner.is_symlink():
        try:
            identity = directory_identity()
        except FileNotFoundError:
            pass  # A previous cleanup removed the directory but left the marker.
        else:
            if owner.readlink() != identity or not directory.is_dir() or directory.is_symlink():
                raise RuntimeError("firmware staging directory was replaced")
            (directory / "pack").unlink(missing_ok=True)
            directory.rmdir()
        owner.unlink()
    sys.exit(0)
try:
    directory.mkdir(mode=0o755)
except FileExistsError:
    sys.exit(1)
try:
    directory.chmod(0o755)
    # Create the marker atomically, without a separate write to its contents.
    owner.symlink_to(directory_identity())
except OSError:
    directory.rmdir()
    raise
sys.exit(bool(signal.sigpending() & signals))
PY_STAGE
  }
  clear_staged_pack() {
    if [ -n "$staged_dir" ] && [ -L "${staged_dir%/*}/$staged_owner" ]; then
      if ! staged_pack_dir remove; then
        echo "WARN: could not clean up firmware staging directory $staged_dir." >&2
        return 1
      fi
    fi
    staged_dir=
    staged_owner=
  }
  trap 'clear_staged_pack || true' EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  for fw in "${optional_packs[@]}"; do
    if ! firmware_pack_ready "$fw"; then
      echo "WARN: ignoring invalid staged GP107 firmware $fw." >&2
      continue
    fi
    dest="/lib/firmware/${fw#target/firmware/}"
    # Choose the path before creating an exclusive staging directory on the
    # destination filesystem so signal cleanup can find it.
    if sudo install -d -m 0755 "${dest%/*}" &&
       staging_name=$(mktemp --dry-run -- "$dest.XXXXXXXXXXXXXXXXXXXXXXXX"); then
      staged_dir=${staging_name::-12}
      staged_owner=".owner.${staging_name: -12}"
      if staged_pack_dir create &&
         sudo install -m 0644 "$fw" "$staged_dir/pack" &&
         firmware_pack_ready "$staged_dir/pack" "${fw##*/}" &&
         sudo mv -fT -- "$staged_dir/pack" "$dest"; then
        clear_staged_pack || break
        continue
      fi
    fi
    echo "WARN: could not install optional firmware $dest; its GPU feature may be unavailable." >&2
    clear_staged_pack || break
  done
  if [ -z "$staged_dir" ]; then
    trap - EXIT HUP INT TERM
  fi
fi

echo "== reload =="
# Clear any retained temporary recovery rule before the replacement module
# creates GPU nodes. Call the helper unconditionally so a failed marker probe
# cannot be mistaken for confirmed absence and skip the required reload.
if ! restore_node_widening_udev_rule; then
  echo "ABORT: could not remove the temporary recovery udev rule before loading nvidia_rs." >&2
  exit 1
fi
# shellcheck disable=SC2086
sudo modprobe nvidia_rs "${nvdriver_modprobe_args[@]}"
if [ "$LOAD_DESKTOP_KMS" = "1" ]; then
  if [ "$HAS_MODESET_KO" = "1" ]; then
    sudo modprobe nvidia_rs_modeset
  fi
  if [ "$HAS_DRM_KO" = "1" ]; then
    sudo modprobe nvidia_rs_drm modeset=1
  fi
fi
if [ "$BUILD_BRIDGES" = "1" ]; then
  sudo modprobe nvidia_rs_uvm_bridge || true
  sudo modprobe nvidia_rs_modeset_bridge || true
fi
if [ "$BIND_DEV_NODES" = "1" ]; then
  if [ -d /sys/module/nvidia ] && [ ! -L /sys/module/nvidia ]; then
    # bind_dev_nodes.sh refuses to cover the stock driver's nodes; failing here under set -e would skip
    # the verify step after the host configuration above has already been written.
    if [ "$AUTOLOAD" = "1" ]; then
      echo "WARN: stock nvidia is still loaded; /dev/nvidia* not bound now; nvdriver-devnodes.service binds them on the next boot, once the blacklist keeps stock nvidia out." >&2
    elif [ "$CONFIGURE_MODPROBE" = "0" ]; then
      echo "WARN: stock nvidia is still loaded; /dev/nvidia* not bound now; nvdriver-devnodes.service binds them at boot once the module loading you manage yourself keeps stock nvidia out." >&2
    else
      echo "WARN: stock nvidia is still loaded; /dev/nvidia* not bound now, and nvdriver-devnodes.service is not enabled (AUTOLOAD=0 does not autoload nvidia_rs at boot)." >&2
      echo "      Rerun with AUTOLOAD=1 to take over at boot, or with BIND_DEV_NODES=0 CONFIGURE_MODPROBE=0 on a host that keeps stock nvidia for another GPU." >&2
    fi
  else
    sudo bash tools/bind_dev_nodes.sh --bind
  fi
fi

echo "== verify =="
loaded=$(modinfo -n nvidia_rs)
built_src=$(modinfo -F srcversion kernel-open/nvidia_rs.ko)
loaded_src=$(cat /sys/module/nvidia_rs/srcversion 2>/dev/null || true)
echo "module file: $loaded"
echo "built srcversion: $built_src, loaded: $loaded_src"
[ -n "$loaded_src" ] && [ "$built_src" = "$loaded_src" ] || {
  echo "ABORT: loaded nvidia_rs srcversion differs from freshly built module" >&2
  exit 1
}
# Only report successful binding when the explicit single-device target
# really belongs to nvdriver. Existing wildcard/legacy modes are unchanged.
if [ "$UNLOAD_STOCK" = "0" ]; then
  target=$(nvdriver_effective_pci_target "${nvdriver_modprobe_args[@]}")
  if [[ "$target" =~ ^[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-1][0-9a-fA-F]\.[0-7]$ ]]; then
    nvdriver_verify_target /sys/bus/pci "$target" || {
      echo "ABORT: selected PCI device $target is not bound to nvidia_rs; module identity alone is not GPU verification." >&2
      exit 1
    }
  fi
fi
restore_node_widening_udev_rule || echo "WARN: could not remove the temporary recovery udev rule after verified installation." >&2
if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ]; then
  if ! sudo systemctl start nvidia-persistenced 2>/dev/null; then
    echo "ERROR: nvdriver installation verified, but nvidia-persistenced did not restart; check 'systemctl status nvidia-persistenced'." >&2
    echo "The saved restart obligation at $persistenced_restart_dir is preserved for another run." >&2
    exit 1
  fi
  if ! clear_persistenced_restart_obligation; then
    echo "ERROR: nvdriver installation verified and nvidia-persistenced started, but the saved restart obligation at $persistenced_restart_dir could not be cleared." >&2
    exit 1
  fi
fi
echo "nvdriver installed and verified."
if [ -e /etc/systemd/system/nvdriver-tune.service ] && command -v systemctl >/dev/null 2>&1; then
  # Re-check the persisted operator policy under the policy lock so an earlier opted-in
  # install cannot start nvdriver-tune after a later AUTO_TUNE=0 / NVDRIVER_AUTO_TUNE=0 run,
  # and match the AUTOLOAD=1 || CONFIGURE_MODPROBE=0 enable gate so AUTOLOAD=0 trial installs
  # never start calibration right away.
  acquire_policy_lock
  if [ "$AUTO_TUNE" = "1" ] && { [ "$AUTOLOAD" = "1" ] || [ "$CONFIGURE_MODPROBE" = "0" ]; } && ! saved_auto_tune_disabled && [ -e /etc/systemd/system/nvdriver-tune.service ]; then
    sudo systemctl start nvdriver-tune.service 2>/dev/null || true
  fi
  release_policy_lock
fi

install_volta_forever
