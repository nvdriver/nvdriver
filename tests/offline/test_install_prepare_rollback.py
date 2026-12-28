"""Run install.sh's prepare/unbind rollback in a private namespace.

Only shell ordering is tested. The fake sysfs operations do not show that a
GPU can be unbound or that a runtime worker restarts.
"""
from pathlib import Path
import contextlib
import re
import shutil
import subprocess
import tempfile
import unittest

from test_dev_loop_and_fw_extractor import sandboxed_bind_script
from test_uninstall_unbind_order import sandbox_works

ROOT = Path(__file__).resolve().parents[2]
HOOKS = r'''
make() { :; }
mokutil() { return 1; }
mountpoint() {
  local path=${@: -1}
  [ -r /work/proc/self/mountinfo ] || return 1
  if awk -v dst="$path" '$5 == dst { found = 1 } END { exit !found }' /work/proc/self/mountinfo; then
    return 0
  fi
  return 32
}
mount() {
  printf 'mount:%s\n' "$*" >> /work/events
  [ "$1" = --bind ] || return 0
  local src=$2 dst=$3 id
  id=$(($(wc -l < /work/proc/self/mountinfo) + 1))
  printf '%s 1 0:5 /%s %s rw - rootfs rootfs rw\n' "$id" "${src##*/}" "$dst" >> /work/proc/self/mountinfo
  return 0
}
replace_gpu_binding() {
  local driver=/sys/bus/pci/drivers/nvidia_rs bdf=$1
  rm -rf "$driver/$bdf"
  mkdir -p "$driver/$bdf"
}
# Model a concurrent rebind handing the saved GPU's minor to another GPU while
# the saved PCI device keeps its identity at 0000:01:00.0.
swap_minor_owner() {
  [ ! -e /work/minor-owner-swapped ] || return 0
  mkdir -p /sys/bus/pci/drivers/nvidia_rs/0000:02:00.0
  printf '1\n' > /work/minors/0000:01:00.0
  printf '0\n' > /work/minors/0000:02:00.0
  printf 'swap-minor-owner\n' >> /work/events
  touch /work/minor-owner-swapped
}
acl_bits() {
  case "$1" in
    0) printf '%s' '---' ;; 1) printf '%s' '--x' ;; 2) printf '%s' '-w-' ;; 3) printf '%s' '-wx' ;;
    4) printf '%s' 'r--' ;; 5) printf '%s' 'r-x' ;; 6) printf '%s' 'rw-' ;; 7) printf '%s' 'rwx' ;;
  esac
}
# The driver recreates its nodes with its default policy on rebind. The
# fixture keeps each node's effective ownership, mode and ACL in sidecar files
# so the rollback path must reproduce them through chown/chmod/setfacl.
recreate_policy_nodes() {
  [ "${RECREATE_POLICY_NODES:-0}" = 1 ] || return 0
  [ -e /work/policy-recreated ] && return 0
  touch /work/policy-recreated
  local f created_policy=0:0:666
  if [ -r /sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode ] &&
     [ "$(cat /sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode 2>/dev/null)" = 0 ]; then
    created_policy=0:0:600
  fi
  for f in /work/nodepolicy/*; do
    [ -f "$f" ] || continue
    printf '%s\n' "$created_policy" > "$f"
  done
  if [ -d /work/nodeacl ]; then
    for f in /work/nodeacl/*; do
      [ -f "$f" ] && rm -f "$f"
    done
  fi
  # Creation rules (udev or a device manager) can add an extended ACL even
  # when the saved node had none.
  if [ -d /work/recreated-acls ]; then
    mkdir -p /work/nodeacl
    for f in /work/recreated-acls/*; do
      [ -f "$f" ] || continue
      cp -- "$f" "/work/nodeacl/${f##*/}"
    done
  fi
  printf 'recreate-policy-nodes\n' >> /work/events
}
# Model the installed widening rule for a saved node unless an installed
# emergency recovery lock rule withholds it by exact kernel name.
widen_node_policy() {
  local key=$1 name=$2 f=/work/nodepolicy/$1 u g m rule rule_file
  [ -f "$f" ] || return 0
  for rule_file in /run/udev/rules.d/*.rules; do
    [ -f "$rule_file" ] || continue
    while IFS= read -r rule; do
      case "$rule" in
        *"KERNEL==\"$name\""*"MODE=\"0000\""*) return 0 ;;
      esac
    done < "$rule_file"
  done
  IFS=: read -r u g m < "$f"
  printf '%s:%s:666\n' "$u" "$g" > "$f"
}
# The installed DRM rule also applies TAG+="uaccess", so udev grants the active
# seat user an ACL on the recreated DRM node. Model the ordered rule files:
# systemd's 73-seat-late.rules queues the uaccess builtin when the tag is still
# present, and that queued builtin later applies the ACL without rechecking the
# tag. A PCI-scoped tag removal before 73 is therefore required; MODE="0000" or
# a tag removal in a later 99 rule cannot cancel an already queued builtin.
apply_drm_active_seat_acl() {
  local key=$1 name=$2 rule_file base rule tag=1 queued=0 bdf
  [ "${ACTIVE_SEAT_UACCESS:-0}" = 1 ] || return 0
  [ -f "/work/nodepolicy/$key" ] || return 0
  bdf=$(readlink -f "/sys/class/drm/$name/device" 2>/dev/null || true)
  bdf=${bdf##*/}
  for rule_file in /run/udev/rules.d/*.rules; do
    [ -f "$rule_file" ] || continue
    base=${rule_file##*/}
    if [[ "$base" > "73-seat-late.rules" || "$base" = "73-seat-late.rules" ]] &&
       [ "$queued" = 0 ] && [ "$tag" = 1 ]; then
      queued=1
    fi
    while IFS= read -r rule; do
      case "$rule" in
        *"KERNEL==\"$name\""*"TAG-=\"uaccess\""*)
          if [ -n "$bdf" ]; then
            case "$rule" in
              *"DEVPATH==\"*/$bdf/*\""*) tag=0 ;;
            esac
          else
            tag=0
          fi ;;
      esac
    done < "$rule_file"
  done
  if [ "$queued" = 0 ] && [ "$tag" = 1 ]; then
    queued=1
  fi
  [ "$queued" = 1 ] || return 0
  mkdir -p /work/nodeacl
  printf 'user::rw-\nuser:1000:rw-\ngroup::r--\nmask::rw-\nother::---\n' \
    > "/work/nodeacl/$key"
  printf 'active-seat-acl:%s\n' "$name" >> /work/events
}
widen_drm_node_policy() {
  local key=$1 name=$2
  [ "${ACTIVE_SEAT_UACCESS:-0}" = 1 ] || return 0
  widen_node_policy "$key" "$name"
  apply_drm_active_seat_acl "$key" "$name"
}
# A udev add event queued by a bind can be processed after the installer exits.
deliver_pending_udev_add() {
  [ -f /work/udev-pending ] || return 0
  printf 'udevadm:late-add\n' >> /work/events
  local f
  for f in /work/nodepolicy/_dev_nvidia-rs-rmapi-gpu*; do
    [ -f "$f" ] || continue
    widen_node_policy "${f##*/}" "${f##*/_dev_}"
  done
  widen_node_policy _dev_nvidia-rs-modeset nvidia-rs-modeset
  local f
  for f in /work/nodepolicy/_dev_dri_*; do
    [ -f "$f" ] || continue
    widen_drm_node_policy "${f##*/}" "${f##*/_dev_dri_}"
  done
  rm -f /work/udev-pending
}
if [ "${NO_ACL_TOOLS:-0}" = 1 ]; then
  command() {
    if [ "$1" = -v ] && { [ "$2" = getfacl ] || [ "$2" = setfacl ]; }; then
      return 1
    fi
    builtin command "$@"
  }
  ls() {
    if [ "$1" = -ld ]; then
      local path=${@: -1} key
      key=${path//\//_}
      if [ -f "/work/nodeacl/$key" ]; then
        printf -- '-rw-------+ 1 0 0 0 Jan  1 00:00 %s\n' "$path"
      else
        printf -- '-rw-rw-rw- 1 0 0 0 Jan  1 00:00 %s\n' "$path"
      fi
      return 0
    fi
    command ls "$@"
  }
else
  getfacl() {
    local path=${@: -1} key
    key=${path//\//_}
    if [ -f "/work/nodeacl/$key" ]; then
      command cat "/work/nodeacl/$key"
    else
      printf 'user::rw-\ngroup::r--\nother::r--\n'
    fi
  }
  setfacl() { return 0; }
fi
# A native /dev/nvidia0 node is a bind of /dev/null; stat reports the c3:0
# device number so is_native_gpu_node accepts it.
stat() {
  if [ "$1" = -Lc ] && [ "$2" = '%u:%g:%a' ]; then
    local path=${@: -1} key
    key=${path//\//_}
    if [ -f "/work/nodepolicy/$key" ]; then
      command cat "/work/nodepolicy/$key"
      return 0
    fi
    command stat "$@"
    return $?
  fi
  if [ "$1" = -Lc ] && [ "$3" = /dev/nvidia0 ]; then
    # Replace the rebound binding with a same-address, same-minor, same-attribute
    # successor before the final native-node check consumes it.
    if [ -n "${REPLACE_NATIVE_BINDING:-}" ] &&
       [ ! -e /work/native-binding-replaced ] &&
       grep -q "^bind:$REPLACE_NATIVE_BINDING$" /work/events; then
      replace_gpu_binding "$REPLACE_NATIVE_BINDING"
      printf 'replace-native-binding:%s\n' "$REPLACE_NATIVE_BINDING" >> /work/events
      touch /work/native-binding-replaced
    fi
    # Replace the binding when the final nvidia-persistenced recheck reads
    # it, after the first post-bind verification already passed.
    if [ -n "${REPLACE_NATIVE_BINDING_ON_RECHECK:-}" ] &&
       [ ! -e /work/native-binding-replaced ] &&
       grep -q "^bind:$REPLACE_NATIVE_BINDING_ON_RECHECK$" /work/events; then
      rechecks=$(cat /work/post-bind-native-stats 2>/dev/null || echo 0)
      rechecks=$((rechecks + 1))
      printf '%s\n' "$rechecks" > /work/post-bind-native-stats
      if [ "$rechecks" -eq 2 ]; then
        replace_gpu_binding "$REPLACE_NATIVE_BINDING_ON_RECHECK"
        printf 'replace-native-binding:%s\n' "$REPLACE_NATIVE_BINDING_ON_RECHECK" >> /work/events
        touch /work/native-binding-replaced
      fi
    fi
    printf 'c3:0\n'
    return 0
  fi
  if [ -n "${REPLACE_RECOVERED_BINDING_ON_CHECK:-}" ] &&
     [ "$1" = -c ] && [ "$2" = '%d:%i' ] &&
     [ "${@: -1}" = "/sys/bus/pci/drivers/nvidia_rs/$REPLACE_RECOVERED_BINDING_ON_CHECK" ]; then
    local seen
    seen=$(cat /work/recovered-binding-stats 2>/dev/null || echo 0)
    seen=$((seen + 1))
    printf '%s\n' "$seen" > /work/recovered-binding-stats
    if [ "$seen" -eq 3 ]; then
      replace_gpu_binding "$REPLACE_RECOVERED_BINDING_ON_CHECK"
      printf 'replace-recovered-binding:%s\n' "$REPLACE_RECOVERED_BINDING_ON_CHECK" >> /work/events
    fi
  fi
  command stat "$@"
}
# A different PCI device instance at the same address: the attributes
# install.sh snapshots no longer match.
replace_pci_device() {
  local device=/sys/bus/pci/devices/$1
  printf '0x10de\n' > "$device/vendor"
  printf '0x1b80\n' > "$device/device"
  printf '0x10de\n' > "$device/subsystem_vendor"
  printf '0x1041\n' > "$device/subsystem_device"
}
replace_drm_node() {
  local name=$1 old=/sys/bus/pci/devices/0000:01:00.0 new=/sys/bus/pci/devices/0000:03:00.0
  mkdir -p "$new"
  cp -- "$old/vendor" "$old/device" "$old/subsystem_vendor" "$old/subsystem_device" "$new/"
  rm -f "/sys/class/drm/$name/device"
  ln -s "$new" "/sys/class/drm/$name/device"
  printf 'replace-drm-node:%s\n' "$name" >> /work/events
}
rebind_gpu() {
  local driver=/sys/bus/pci/drivers/nvidia_rs bdf=0000:01:00.0
  replace_gpu_binding "$bdf"
  touch "$driver/$bdf/prepare_remove"
}
# install.sh reads the nvidia-persistenced state before touching a device.
# The fixture reports it inactive, or active until install.sh stops it when
# PERSISTENCED_ACTIVE=1, so the prepare path is reached either way.
systemctl() {
  case "$1" in
    show)
      [ "${FAIL_PERSISTENCED_SHOW:-0}" != 1 ] || return 1
      if [ "${REBIND_AFTER_SNAPSHOT:-}" = 1 ] && [ ! -e /work/rebound ]; then
        rebind_gpu
        touch /work/rebound
      fi
      if [ "${PERSISTENCED_ACTIVE:-}" = 1 ] && [ ! -e /work/persistenced-stopped ]; then
        echo active
      else
        echo inactive
      fi ;;
    *) return 1 ;;
  esac
}
modinfo() {
  if [ "$1" = -n ] && [ -f "/work/module-images/${2:-}.ko" ]; then
    printf '/work/module-images/%s.ko\n' "$2"
    return 0
  fi
  echo fixture
}
objcopy() {
  local out
  if [ "$1" = --dump-section ]; then
    case "${2:-}" in
      .note.gnu.build-id=*)
        out=${2#.note.gnu.build-id=}
        if [ -r /work/fake-build-id ]; then
          command cp -- /work/fake-build-id "$out"
          return $?
        fi ;;
    esac
  fi
  return 1
}
lsmod() { cat /work/modules; }
journalctl() {
  if [ -n "${REBOOT_REQUIRED_BDF:-}" ]; then
    printf 'nvidia_rs %s: nvidia_rs: GP107 retirement failed, reboot required before reuse or unload\n' \
      "$REBOOT_REQUIRED_BDF"
  fi
}
dmesg() { return 0; }
# install.sh saves each GPU's minor through tools/nvdriver_gpu_minor.py run
# under timeout, which execs sudo directly. The fixture reports minor 0 unless
# /work/minors/<bdf> sets one.
timeout() {
  case "$*" in
    *"tools/nvdriver_gpu_minor.py "*)
      if [ "${REBIND_DURING_SNAPSHOT:-}" = 1 ]; then rebind_gpu; fi
      local bdf=${*: -1}
      # Revalidate the binding just before an address-based unbind: replace
      # it during that read, after the loop's earlier identity check.
      if [ "${REPLACE_PREPARED_ON_UNBIND_CHECK:-}" = "$bdf" ] &&
         [ ! -e /work/prepared-replaced ] &&
         grep -q "^prepare:$bdf$" /work/events; then
        replace_gpu_binding "$bdf"
        printf '2\n' > "/work/minors/$bdf"
        touch /work/prepared-replaced
      fi
      if [ "${REPLACE_LEGACY_ON_DETACH_CHECK:-}" = "$bdf" ] &&
         [ ! -e /work/detach-replaced ] &&
         grep -q '^unbind:' /work/events; then
        replace_gpu_binding "$bdf"
        printf '2\n' > "/work/minors/$bdf"
        touch /work/detach-replaced
      fi
      # Replace the PCI device after the post-bind identity check, while a
      # restored binding's minor is being read during rollback.
      if [ "${REPLACE_ON_POST_BIND_MINOR:-}" = "$bdf" ] &&
         [ ! -e /work/minor-replaced ] &&
         grep -q '^bind:' /work/events; then
        replace_pci_device "$bdf"
        touch /work/minor-replaced
      fi
      # Enable VFs or break the live VF count after prepare_remove, just
      # before the pre-unbind revalidation reads the device minor.
      if [ "${ENABLE_VFS_BEFORE_UNBIND:-}" = "$bdf" ] &&
         [ ! -e /work/vfs-enabled ] &&
         grep -q "^prepare:$bdf$" /work/events &&
         [ -f "/sys/bus/pci/devices/$bdf/sriov_numvfs" ]; then
        printf '2\n' > "/sys/bus/pci/devices/$bdf/sriov_numvfs"
        touch /work/vfs-enabled
      fi
      if [ "${BREAK_VF_COUNT_BEFORE_UNBIND:-}" = "$bdf" ] &&
         [ ! -e /work/vfs-broken ] &&
         grep -q "^prepare:$bdf$" /work/events &&
         [ -e "/sys/bus/pci/devices/$bdf/sriov_numvfs" ]; then
        rm -f "/sys/bus/pci/devices/$bdf/sriov_numvfs"
        mkdir -p "/sys/bus/pci/devices/$bdf/sriov_numvfs"
        touch /work/vfs-broken
      fi
      if [ -n "${WRONG_MINOR_AFTER_BIND:-}" ] &&
         [ "$bdf" = "$WRONG_MINOR_AFTER_BIND" ] &&
         grep -q "^bind:$bdf$" /work/events; then
        echo 9
        return 0
      fi
      if [ -f "/work/minors/$bdf" ]; then cat "/work/minors/$bdf"; else echo 0; fi ;;
    *) printf 'unexpected:timeout %s\n' "$*" >> /work/events; return 98 ;;
  esac
}
sudo() {
  # The coexistence udev policy fixture lives under /etc/udev/rules.d; keep
  # its ordinary file operations inside the sandbox instead of the fixture
  # whitelist for node-policy and module state.
  case "$*" in
    *"/etc/udev/rules.d/"*|*"/etc/udev/rules.d "*|*"/.nvdriver-policy."*)
      command "$@"; return $? ;;
  esac
  case "$1" in
    systemctl)
      printf 'systemctl:%s\n' "${*:2}" >> /work/events
      if [ "$2" = start ] && [ "$3" = nvidia-persistenced ] &&
         [ "${FAIL_PERSISTENCED_START:-0}" = 1 ]; then
        return 1
      fi
      return 0 ;;
    test)
      shift
      if [ "${FAIL_RECOVERY_MARKER_PROBE:-0}" = 1 ] &&
         [ "$1" = -e ] && [ "$2" = /run/nvdriver/recovery-lock-installed ] &&
         { [ "${FAIL_RECOVERY_MARKER_PROBE_AFTER_MODPROBE:-0}" != 1 ] ||
           grep -q '^modprobe:nvidia_rs' /work/events; }; then
        printf 'recovery-marker-probe-failed\n' >> /work/events
        return 2
      fi
      test "$@"; return $? ;;
    sh)
      if [ "$2" = "-c" ]; then shift 2; sh -c "$@" _ ${@:2}; return $?; fi
      printf 'unexpected:%s\n' "$*" >> /work/events; return 98 ;;
    mkdir|rm)
      local state_dir=${NVDRIVER_NODE_POLICY_STATE_DIR:-/run/nvdriver/device-node-policy}
      local restart_dir=${state_dir%/}
      restart_dir=${restart_dir%/*}/persistenced-restart
      # install.sh's policy lock (master), redirected into the sandbox.
      case "$*" in
        "mkdir -p -- /work"|"mkdir -- /work/policy.lock"|"rm -rf -- /work/policy.lock") command "$@"; return ;;
      esac
      if [[ "$*" == "rm -f /run/udev/rules.d/"* ]]; then
        local removed=${*: -1}
        command "$@" || return $?
        command rm -f -- "/work/udev-rules/${removed##*/}"
        return 0
      fi
      if [ "$*" = "rm -rf -- $state_dir" ] || [[ "$*" == "rm -f -- $state_dir/"* ]] ||
         [ "$*" = "rm -rf -- $restart_dir" ] ||
         [ "$*" = "mkdir -p /run/udev/rules.d" ] ||
         [[ "$*" == "rm -f -- /run/nvdriver/"* ]]; then
        command "$@"; return
      fi
      printf 'unexpected:%s\n' "$*" >> /work/events; return 98 ;;
    install)
      local state_dir=${NVDRIVER_NODE_POLICY_STATE_DIR:-/run/nvdriver/device-node-policy}
      local restart_dir=${state_dir%/}
      restart_dir=${restart_dir%/*}/persistenced-restart
      case "${*:2}" in
        "-d -m 0700 -- $restart_dir")
          if [ "${FAIL_PERSISTENCED_OBLIGATION:-0}" = 1 ]; then
            return 1
          fi
          command "$@"; return $? ;;
        "-d -m 0700 -- $state_dir"|"-m 0600 /dev/null $state_dir/"*|"-d -m 0700 -- /run/nvdriver"|"-m 0600 /dev/null /run/nvdriver/"*)
          command "$@"; return $? ;;
        "-d -m 0755 /lib/modules/"*|"-m 0644 "*"/lib/modules/"*) return 0 ;;
        "-m 0644 "*" /run/udev/rules.d/"*)
          local dest=${@: -1}
          command "$@" || return $?
          mkdir -p /work/udev-rules
          command cp -- "$dest" "/work/udev-rules/${dest##*/}"
          return $? ;;
      esac
      printf 'unexpected:%s\n' "$*" >> /work/events; return 98 ;;
    depmod) return 0 ;;
    modprobe)
      printf 'modprobe:%s\n' "${*:2}" >> /work/events
      if [ "${CREATE_RECOVERY_MARKER_ON_MODPROBE:-0}" = 1 ]; then
        mkdir -p /run/nvdriver
        : > /run/nvdriver/recovery-lock-installed
      fi
      [ "${MODPROBE_FAIL:-0}" != 1 ] ;;
    cat)
      local state_dir=${NVDRIVER_NODE_POLICY_STATE_DIR:-/run/nvdriver/device-node-policy}
      if [[ "${@: -1}" == "$state_dir/"* ]]; then
        command "$@"; return $?
      fi
      printf 'unexpected:%s\n' "$*" >> /work/events; return 98 ;;
    mv)
      local state_dir=${NVDRIVER_NODE_POLICY_STATE_DIR:-/run/nvdriver/device-node-policy}
      if [ "${*:2}" = "-f -- $state_dir/snapshot.tmp $state_dir/snapshot" ]; then
        command "$@"; return $?
      fi
      printf 'unexpected:%s\n' "$*" >> /work/events; return 98 ;;
    timeout)
      if [ "$*" = "timeout -k 5 30 systemctl stop nvidia-persistenced" ]; then
        touch /work/persistenced-stopped
        return 0
      fi
      printf 'unexpected:%s\n' "$*" >> /work/events; return 98 ;;
    umount)
      printf 'umount:%s\n' "${@: -1}" >> /work/events
      if [ -r /work/proc/self/mountinfo ]; then
        local target=${@: -1}
        awk -v dst="$target" '$5 != dst' /work/proc/self/mountinfo > /work/proc/self/mountinfo.next
        command mv /work/proc/self/mountinfo.next /work/proc/self/mountinfo
      fi
      recreate_policy_nodes
      if [ "${REBIND_ON_ALIAS_UNMOUNT:-}" = 1 ] && [ ! -e /work/rebound ]; then
        rebind_gpu
        touch /work/rebound
      fi
      return 0 ;;
    chown)
      local spec= path=${@: -1} key uid gid mode old_uid old_gid
      for arg in "${@:2}"; do
        case "$arg" in [0-9]*:[0-9]*) spec=$arg ;; esac
      done
      key=${path//\//_}
      printf 'chown:%s %s\n' "$spec" "$path" >> /work/events
      [ -n "$spec" ] || return 1
      uid=${spec%%:*}
      gid=${spec#*:}
      if [ -f "/work/nodepolicy/$key" ]; then
        IFS=: read -r old_uid old_gid mode < "/work/nodepolicy/$key"
      else
        old_uid=0; old_gid=0; mode=666
      fi
      mkdir -p /work/nodepolicy
      printf '%s:%s:%s\n' "$uid" "$gid" "$mode" > "/work/nodepolicy/$key"
      if [ -n "${REPLACE_DRM_BEFORE_MODE:-}" ] && [ "$path" = "$REPLACE_DRM_BEFORE_MODE" ] &&
         [ ! -e /work/drm-before-mode-replaced ]; then
        replace_drm_node "${path##*/}"
        touch /work/drm-before-mode-replaced
      fi
      if [ -n "${SWAP_MINOR_OWNER_AFTER_CHOWN:-}" ] &&
         [ "$path" = "$SWAP_MINOR_OWNER_AFTER_CHOWN" ]; then
        swap_minor_owner
      fi
      return 0 ;;
    chmod)
      local mode=$2 path=${@: -1} key uid gid old_mode user_perm mask other_perm
      key=${path//\//_}
      printf 'chmod:%s %s\n' "$mode" "$path" >> /work/events
      # FAIL_CHMOD models the restored mode failing after the node was locked
      # down to mode 0000.
      if [ "${FAIL_CHMOD:-0}" = 1 ] && [ "$mode" != 0000 ]; then
        return 1
      fi
      if [ -f "/work/nodepolicy/$key" ]; then
        IFS=: read -r uid gid old_mode < "/work/nodepolicy/$key"
      else
        uid=0; gid=0
      fi
      mkdir -p /work/nodepolicy
      printf '%s:%s:%s\n' "$uid" "$gid" "$mode" > "/work/nodepolicy/$key"
      # GNU chmod rewrites ACL_USER_OBJ, ACL_MASK and ACL_OTHER from the
      # mode bits and keeps group:: and named entries.
      if [ -f "/work/nodeacl/$key" ]; then
        user_perm=$(acl_bits $(( (8#$mode >> 6) & 7 )))
        mask=$(acl_bits $(( (8#$mode >> 3) & 7 )))
        other_perm=$(acl_bits $(( 8#$mode & 7 )))
        sed -i \
          -e "s/^user::.*/user::$user_perm/" \
          -e "s/^mask::.*/mask::$mask/" \
          -e "s/^other::.*/other::$other_perm/" \
          "/work/nodeacl/$key"
      fi
      if [ -n "${REPLACE_DRM_AFTER_LOCK:-}" ] && [ "$path" = "$REPLACE_DRM_AFTER_LOCK" ] &&
         [ "$mode" = 0000 ] && [ ! -e /work/drm-after-lock-replaced ]; then
        replace_drm_node "${path##*/}"
        touch /work/drm-after-lock-replaced
      fi
      if [ -n "${SWAP_MINOR_OWNER_AFTER_LOCK:-}" ] &&
         [ "$path" = "$SWAP_MINOR_OWNER_AFTER_LOCK" ] && [ "$mode" = 0000 ]; then
        swap_minor_owner
      fi
      return 0 ;;
    setfacl)
      local acl_file= remove_extended=0 path=${@: -1} key
      for arg in "${@:2}"; do
        case "$arg" in
          --set-file=*) acl_file=${arg#--set-file=} ;;
          -b) remove_extended=1 ;;
        esac
      done
      key=${path//\//_}
      printf 'setfacl:%s\n' "$*" >> /work/events
      [ "${NO_ACL_TOOLS:-0}" != 1 ] || return 1
      if [ "$remove_extended" = 1 ]; then
        rm -f "/work/nodeacl/$key"
        return 0
      fi
      [ -n "$acl_file" ] && [ -r "$acl_file" ] || return 1
      mkdir -p /work/nodeacl
      cp -- "$acl_file" "/work/nodeacl/$key" || return 1
      return 0 ;;
    bash)
      # The alias snapshot: no /dev/nvidia aliases are bound unless ALIASES=1.
      if [ "$#" = 3 ] && [ "$2 $3" = "tools/bind_dev_nodes.sh --list-bound" ]; then
        [ "${FAIL_ALIAS_LIST:-0}" != 1 ] || return 1
        case "${ALIASES:-}" in
          1) printf 'nvidia0\n' ;;
          2) printf 'nvidia0\nnvidia1\n' ;;
        esac
        return 0
      fi
      case "$2 $3" in
        "tools/bind_dev_nodes.sh --list-bound") return 0 ;;
        "tools/bind_dev_nodes.sh --check-bind")
          if [ "${REAL_BIND_NODES:-0}" = 1 ]; then
            if [ -n "${REPLACE_BEFORE_ALIAS_PREFLIGHT:-}" ] &&
               [ ! -e /work/alias-preflight-replaced ]; then
              replace_gpu_binding "$REPLACE_BEFORE_ALIAS_PREFLIGHT"
              printf 'replace-alias-preflight:%s\n' "$REPLACE_BEFORE_ALIAS_PREFLIGHT" >> /work/events
              touch /work/alias-preflight-replaced
            fi
            printf 'check-bind:%s\n' "$*" >> /work/events
            /bin/bash /work/tools/bind_dev_nodes.sh "${@:3}"
            return $?
          fi
          return 0 ;;
        "tools/bind_dev_nodes.sh --bind")
          printf 'alias-bind:%s\n' "$*" >> /work/events
          [ "${FAIL_ALIAS_BIND:-}" != 1 ] || return 1
          if [ "${ALIAS_BIND_QUEUES_UDEV:-0}" = 1 ]; then
            touch /work/udev-pending
          fi
          if [ -n "${PUBLISH_ALIAS_ON_BIND:-}" ]; then
            for alias in $PUBLISH_ALIAS_ON_BIND; do
              source=/dev/nvidia-rs-rmapi-gpu${alias#nvidia}
              if [ -e "/dev/$alias" ] || [ -L "/dev/$alias" ]; then
                printf 'alias-publish-before:%s:present\n' "$alias" >> /work/events
              else
                printf 'alias-publish-before:%s:absent\n' "$alias" >> /work/events
              fi
              ln -s "$source" "/dev/$alias"
              if [ -e "$source" ] && [ -e "/dev/$alias" ] &&
                 [ "/dev/$alias" -ef "$source" ]; then
                printf 'alias-publish-after:%s:same\n' "$alias" >> /work/events
              else
                printf 'alias-publish-after:%s:different\n' "$alias" >> /work/events
              fi
            done
          fi
          if [ "${REAL_BIND_NODES:-0}" = 1 ]; then
            /bin/bash /work/tools/bind_dev_nodes.sh "${@:3}"
            return $?
          fi
          return 0 ;;
      esac
      printf 'unexpected:%s\n' "$*" >> /work/events; return 98 ;;
    tee)
      local state_dir=${NVDRIVER_NODE_POLICY_STATE_DIR:-/run/nvdriver/device-node-policy}
      if [[ "$2" == "$state_dir/"* ]]; then
        if [ "${FAIL_SNAPSHOT_ACL_WRITE:-0}" = 1 ] && [[ "$2" == *node-acl.* ]]; then
          return 1
        fi
        if [ "${FAIL_SNAPSHOT_COMMIT:-0}" = 1 ] && [[ "$2" == *snapshot.tmp ]]; then
          return 1
        fi
        command "$@" >/dev/null
        return $?
      fi
      if [ "$2" = /sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode ]; then
        command "$@" >/dev/null
        return $?
      fi
      local data
      IFS= read -r data || true
      case "$2" in
        */prepare_remove)
          local bdf=${2#/sys/bus/pci/drivers/nvidia_rs/}
          bdf=${bdf%/prepare_remove}
          recreate_policy_nodes
          printf 'prepare:%s\n' "$bdf" >> /work/events
          if [ "${REPLACE_LEGACY_ON_PREPARE:-}" = "$bdf" ] && [ ! -e /work/legacy-replaced ]; then
            replace_gpu_binding 0000:01:00.0
            printf '2\n' > /work/minors/0000:01:00.0
            touch /work/legacy-replaced
          fi
          if [ "${FAIL_PREPARE:-}" = 1 ] || [ "${FAIL_PREPARE:-}" = "$bdf" ]; then
            return 1
          fi
          ;;
        */unbind)
          recreate_policy_nodes
          printf 'unbind:%s\n' "$data" >> /work/events
          if [ "${FAIL_UNBIND_ONCE:-}" = "$data" ]; then
            local seen
            seen=$(grep -c "^unbind:$data$" /work/events)
            if [ "$seen" -eq 1 ]; then
              return 1
            fi
          fi
          # Replace the binding after the installer's final identity check:
          # the address-based unbind then removes the successor, and the PCI
          # device identity at the address no longer matches the snapshot.
          if [ "${REPLACE_PREPARED_ON_UNBIND:-}" = "$data" ] &&
             [ ! -e /work/unbind-replaced ]; then
            replace_gpu_binding "$data"
            replace_pci_device "$data"
            touch /work/unbind-replaced
          fi
          if [ "${REPLACE_LEGACY_ON_UNBIND:-}" = "$data" ] &&
             [ ! -e /work/legacy-unbind-replaced ]; then
            replace_gpu_binding "$data"
            replace_pci_device "$data"
            touch /work/legacy-unbind-replaced
          fi
          if [ "${ENABLE_VFS_ON_UNBIND:-}" = "$data" ] &&
             [ -f "/sys/bus/pci/devices/$data/sriov_numvfs" ]; then
            printf '2\n' > "/sys/bus/pci/devices/$data/sriov_numvfs"
          fi
          if [ -L "/sys/bus/pci/devices/$data/driver" ]; then
            rm -f "/sys/bus/pci/devices/$data/driver"
          fi
          if [ "${STICKY_BIND:-}" != 1 ]; then
            rm -rf "/sys/bus/pci/drivers/nvidia_rs/$data"
          fi
          # The kernel can complete the unbind before the write reports failure.
          if [ "${FAIL_UNBIND_AFTER_EFFECT:-}" = "$data" ]; then
            return 1
          fi
          ;;
        */bind)
          printf 'bind:%s\n' "$data" >> /work/events
          if [ -r /sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode ]; then
            printf 'bind-device-mode:%s\n' \
              "$(cat /sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode 2>/dev/null)" \
              >> /work/events
          fi
          touch /work/udev-pending
          if [ "${FAIL_BIND:-}" = "$data" ]; then
            return 1
          fi
          # Leave an unverified binding behind when the bind write fails.
          if [ "${FAIL_BIND_WITH_DEVICE:-}" = "$data" ] &&
             [ ! -e /work/bind-device-appeared ]; then
            mkdir -p "/sys/bus/pci/drivers/nvidia_rs/$data"
            touch /work/bind-device-appeared
            return 1
          fi
          # Fail the first bind attempt while a replacement device appears at
          # the same address: the retry must recheck the PCI identity.
          if [ "${REPLACE_ON_FIRST_BIND:-}" = "$data" ] && [ ! -e /work/bind-replaced ]; then
            replace_pci_device "$data"
            touch /work/bind-replaced
            return 1
          fi
          mkdir -p "/sys/bus/pci/drivers/nvidia_rs/$data"
          if [ -f "/sys/bus/pci/devices/$data/sriov_numvfs" ]; then
            read -r _numvfs < "/sys/bus/pci/devices/$data/sriov_numvfs"
            printf '%s\n' "$_numvfs" > "/sys/bus/pci/drivers/nvidia_rs/$data/sriov_numvfs"
          fi
          recreate_policy_nodes
          if [ "${RECORD_BIND_BINDING:-}" = 1 ]; then
            printf 'bound-binding:%s:%s\n' "$data" \
              "$(stat -c '%d:%i' "/sys/bus/pci/drivers/nvidia_rs/$data")" >> /work/events
          fi
          # Replace the device right after a successful address-based bind.
          if [ "${REPLACE_AFTER_BIND:-}" = "$data" ] && [ ! -e /work/bind-replaced ]; then
            replace_pci_device "$data"
            touch /work/bind-replaced
          fi
          ;;
        *) printf 'unexpected:%s\n' "$*" >> /work/events; return 98 ;;
      esac
      ;;
    insmod)
      local module=${2:-} rule_file rule lock=absent mode=666
      module=${module##*/}
      module=${module%.ko}
      printf 'insmod:%s\n' "$module" >> /work/events
      if [ "$module" = nvidia_rs_modeset ]; then
        if [ -r /sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode ] &&
           [ "$(cat /sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode 2>/dev/null)" = 0 ]; then
          mode=600
        fi
        for rule_file in /run/udev/rules.d/*.rules; do
          [ -f "$rule_file" ] || continue
          while IFS= read -r rule; do
            case "$rule" in
              *"KERNEL==\"nvidia-rs-modeset\""*"MODE=\"0000\""*) lock=present ;;
            esac
          done < "$rule_file"
        done
        printf 'modeset-creation:%s:lock-%s\n' "$mode" "$lock" >> /work/events
        if [ -d /work/nodepolicy ]; then
          printf '0:0:%s\n' "$mode" > /work/nodepolicy/_dev_nvidia-rs-modeset
          widen_node_policy _dev_nvidia-rs-modeset nvidia-rs-modeset
          printf 'modeset-policy:%s\n' \
            "$(cat /work/nodepolicy/_dev_nvidia-rs-modeset 2>/dev/null)" \
            >> /work/events
        fi
      fi
      grep -q "^$module " /work/modules || printf '%s 4096 0\n' "$module" >> /work/modules
      ;;
    rmmod)
      printf 'rmmod:%s\n' "$2" >> /work/events
      if [ "${FAIL_RMMOD:-}" = "$2" ]; then
        return 1
      fi
      if [ "${KEEP_LOADED:-}" = "$2" ]; then
        return 0
      fi
      grep -v "^$2 " /work/modules > /work/modules.next || true
      mv /work/modules.next /work/modules
      ;;
    udevadm)
      printf 'udevadm:%s\n' "${*:2}" >> /work/events
      if [ "$2" = control ]; then
        [ "${FAIL_UDEV_RELOAD:-0}" != 1 ] || return 1
        if [ "${FAIL_UDEV_RELOAD_AFTER_FIRST:-0}" = 1 ]; then
          [ ! -e /work/udev-reload-seen ] || return 1
          : > /work/udev-reload-seen
        fi
        return 0
      fi
      if [ "${FAIL_UDEV_SETTLE:-0}" = 1 ]; then
        if [ "${UDEV_SETTLE_WIDENS:-0}" = 1 ]; then
          local f
          for f in /work/nodepolicy/_dev_nvidia-rs-rmapi-gpu*; do
            [ -f "$f" ] || continue
            widen_node_policy "${f##*/}" "${f##*/_dev_}"
          done
          widen_node_policy _dev_nvidia-rs-modeset nvidia-rs-modeset
          for f in /work/nodepolicy/_dev_dri_*; do
            [ -f "$f" ] || continue
            widen_drm_node_policy "${f##*/}" "${f##*/_dev_dri_}"
          done
        fi
        return 1
      fi
      # The installed rules set MODE="0666" on the shared and per-GPU nodes
      # asynchronously.
      local f
      for f in /work/nodepolicy/_dev_nvidia-rs-rmapi-gpu*; do
        [ -f "$f" ] || continue
        widen_node_policy "${f##*/}" "${f##*/_dev_}"
      done
      widen_node_policy _dev_nvidia-rs-modeset nvidia-rs-modeset
      for f in /work/nodepolicy/_dev_dri_*; do
        [ -f "$f" ] || continue
        widen_drm_node_policy "${f##*/}" "${f##*/_dev_dri_}"
      done
      rm -f /work/udev-pending ;;
    journalctl)
      [ "${LOGS_UNREADABLE:-0}" != 1 ] || return 1
      journalctl "$@"; return $? ;;
    dmesg)
      [ "${LOGS_UNREADABLE:-0}" != 1 ] || return 1
      dmesg "$@"; return $? ;;
    install) printf 'install:%s\n' "$*" >> /work/events; return 1 ;;
    *) printf 'unexpected:%s\n' "$*" >> /work/events; return 98 ;;
  esac
}
'''


@unittest.skipUnless(sandbox_works(), 'requires bubblewrap and unprivileged user namespaces')
class InstallPrepareRollback(unittest.TestCase):
    def exercise(self, devices=('0000:01:00.0',), legacy=(), minors=None,
                 keep_loaded='', fail_prepare='', fail_unbind_once='',
                 fail_rmmod='', companion_modules=(),
                 reboot_bdf='', sticky_bind='0', persistenced_active='0',
                 aliases='0', rebind_during_snapshot='0',
                 rebind_after_snapshot='0', rebind_on_alias_unmount='0',
                 replace_legacy_on_prepare='', replace_prepared_on_unbind_check='',
                 replace_legacy_on_detach_check='', replace_prepared_on_unbind='',
                 replace_legacy_on_unbind='', replace_on_first_bind='',
                 replace_after_bind='', replace_on_post_bind_minor='',
                 fail_alias_bind='0', record_bind_binding='0',
                 fail_unbind_after_effect='', native_nodes=False,
                 replace_native_binding='', real_bind_nodes='0',
                 replace_native_binding_on_recheck='',
                 replace_before_alias_preflight='',
                 policy_nodes=None, policy_acls=None, recreated_acls=None,
                 recreate_policy_nodes='0', no_acl_tools='0',
                 fail_chmod='0', fail_bind_with_device='', return_policy=False,
                 late_udev_after_exit='0',
                 replace_drm_after_lock='', replace_drm_before_mode='', drm_bdf=None,
                 fail_udev_settle='0', udev_settle_widens='0',
                 swap_minor_owner_after_lock='', swap_minor_owner_after_chown='',
                 pci_attributes=None, fail_persistenced_show='0',
                 fail_snapshot_acl_write='0', fail_snapshot_commit='0',
                 fail_bind='', unbound_devices=(), publish_alias_on_bind='',
                 replace_recovered_binding_on_check='', work_dir=None,
                 vf_counts=None, vf_driver_bound=(), enable_vfs_on_unbind='',
                 fail_persistenced_start='0', extra_env=None,
                 logs_unreadable='0', wrong_minor_after_bind='',
                 preexisting_recovery_marker='0', preexisting_recovery_rule='',
                 preexisting_recovery_tag_rule='',
                 fail_recovery_marker_probe='0',
                 fail_recovery_marker_probe_after_modprobe='0',
                 fail_udev_reload='0', create_recovery_marker_on_modprobe='0',
                 udev_rules_prior='', fail_alias_list='0',
                 fail_udev_reload_after_first='0',
                 recovery_device_mode=None,
                 recovery_device_mode_unreadable='0'):
        if work_dir is None:
            ctx = tempfile.TemporaryDirectory()
        else:
            ctx = contextlib.nullcontext(work_dir)
        with ctx as td:
            work = Path(td)
            driver = work / 'sys/bus/pci/drivers/nvidia_rs'
            driver.mkdir(parents=True, exist_ok=True)
            (work / 'minors').mkdir()
            for bdf, minor in (minors or {}).items():
                (work / 'minors' / bdf).write_text(f'{minor}\n')

            def write_pci_device(bdf):
                pci_device = work / 'sys/bus/pci/devices' / bdf
                pci_device.mkdir(parents=True, exist_ok=True)
                vendor, device, subsystem_vendor, subsystem_device = (
                    pci_attributes or {}
                ).get(bdf, ('0x10de', '0x1b06', '0x10de', '0x1040'))
                (pci_device / 'vendor').write_text(f'{vendor}\n')
                (pci_device / 'device').write_text(f'{device}\n')
                (pci_device / 'subsystem_vendor').write_text(f'{subsystem_vendor}\n')
                (pci_device / 'subsystem_device').write_text(f'{subsystem_device}\n')
                if vf_counts and bdf in vf_counts:
                    (pci_device / 'sriov_numvfs').write_text(f'{vf_counts[bdf]}\n')
                    for i in range(int(vf_counts[bdf])):
                        vf_bdf = f'{bdf[:-1]}{i + 1}'
                        vf_device = work / 'sys/bus/pci/devices' / vf_bdf
                        vf_device.mkdir(parents=True, exist_ok=True)
                        virtfn = pci_device / f'virtfn{i}'
                        if not virtfn.is_symlink():
                            virtfn.symlink_to(Path('..') / vf_bdf)
                        if bdf in vf_driver_bound:
                            # A VF bound to a host driver such as pci-stub is
                            # not the kernel's PCI_DEV_FLAGS_ASSIGNED guest
                            # assignment flag that pci_vfs_assigned() checks.
                            vf_driver = work / 'sys/bus/pci/drivers/pci-stub'
                            vf_driver.mkdir(parents=True, exist_ok=True)
                            driver_link = vf_device / 'driver'
                            if not driver_link.is_symlink():
                                driver_link.symlink_to('/sys/bus/pci/drivers/pci-stub')

            for bdf in devices:
                (driver / bdf).mkdir(parents=True)
                if bdf not in legacy:
                    (driver / bdf / 'prepare_remove').touch()
                write_pci_device(bdf)
                if vf_counts and bdf in vf_counts:
                    (driver / bdf / 'sriov_numvfs').write_text(f'{vf_counts[bdf]}\n')
            for bdf in unbound_devices:
                write_pci_device(bdf)
            if recovery_device_mode_unreadable == '1':
                params = work / 'sys/module/nvidia_rs/parameters'
                params.mkdir(parents=True, exist_ok=True)
                (params / 'NVreg_DeviceFileMode').mkdir()
            elif recovery_device_mode is not None:
                params = work / 'sys/module/nvidia_rs/parameters'
                params.mkdir(parents=True, exist_ok=True)
                (params / 'NVreg_DeviceFileMode').write_text(
                    f'{recovery_device_mode}\n')
            module_state = 'nvidia_rs 4096 1\n'
            for module in companion_modules:
                module_state += f'{module} 4096 0\n'
            (work / 'modules').write_text(module_state)
            if companion_modules:
                (work / 'module-images').mkdir(parents=True, exist_ok=True)
                (work / 'fake-build-id').write_text('fixture-build-id\n')
                sig_dir = work / 'sys/module/module/parameters'
                sig_dir.mkdir(parents=True, exist_ok=True)
                (sig_dir / 'sig_enforce').write_text('N\n')
                lockdown_dir = work / 'sys/kernel/security'
                lockdown_dir.mkdir(parents=True, exist_ok=True)
                (lockdown_dir / 'lockdown').write_text('[none]\n')
                for module in companion_modules:
                    (work / 'module-images' / f'{module}.ko').write_text(
                        f'fixture module image {module}\n')
                    notes = work / 'sys/module' / module / 'notes'
                    notes.mkdir(parents=True, exist_ok=True)
                    (notes / '.note.gnu.build-id').write_text(
                        'fixture-build-id\n')
            (work / 'events').touch()
            dev_binds = []
            if policy_nodes:
                (work / 'dev').mkdir(exist_ok=True)
                (work / 'nodepolicy').mkdir(exist_ok=True)
                for rel, (uid, gid, mode) in policy_nodes.items():
                    node_path = work / 'dev' / rel
                    node_path.parent.mkdir(parents=True, exist_ok=True)
                    node_path.write_text('node')
                    key = ('/dev/' + rel).replace('/', '_')
                    (work / 'nodepolicy' / key).write_text(
                        f'{uid}:{gid}:{mode}\n')
                    if not (rel == 'nvidia0' and native_nodes):
                        dev_binds.append((str(node_path), '/dev/' + rel))
                    if rel.startswith('dri/'):
                        name = Path(rel).name
                        drm_dir = work / 'sys/class/drm' / name
                        drm_dir.mkdir(parents=True, exist_ok=True)
                        (drm_dir / 'dev').write_text('0:0\n')
                        drm_device = drm_bdf or devices[0]
                        if drm_bdf and drm_bdf not in devices:
                            write_pci_device(drm_bdf)
                        (drm_dir / 'device').symlink_to(
                            f'/sys/bus/pci/devices/{drm_device}')
                        driver_link = work / 'sys/bus/pci/devices' / drm_device / 'driver'
                        if not driver_link.is_symlink():
                            driver_link.symlink_to('/sys/bus/pci/drivers/nvidia_rs')
            if policy_acls:
                (work / 'nodeacl').mkdir(exist_ok=True)
                for rel, text in policy_acls.items():
                    key = ('/dev/' + rel).replace('/', '_')
                    (work / 'nodeacl' / key).write_text(text)
            if recreated_acls:
                (work / 'recreated-acls').mkdir(exist_ok=True)
                for rel, text in recreated_acls.items():
                    key = ('/dev/' + rel).replace('/', '_')
                    (work / 'recreated-acls' / key).write_text(text)
            if real_bind_nodes == '1':
                (work / 'dev').mkdir(exist_ok=True)
                (work / 'proc/self').mkdir(parents=True)
                (work / 'proc/self/mountinfo').write_text(
                    '1 0 0:1 / / rw - rootfs rootfs rw\n'
                    '2 1 0:5 / /dev rw - devtmpfs devtmpfs rw\n'
                )
                (work / 'tools').mkdir()
                (work / 'dev/nvidia-rs-rmapi-gpu0').write_text('node')
                (work / 'dev/nvidia-rs-rmapi-ctl').write_text('')
                misc = work / 'sys/class/misc/nvidia-rs-rmapi-gpu0'
                misc.mkdir(parents=True)
                (misc / 'dev').write_text('0:0\n')
                (work / 'tools/nvdriver_gpu_minor.py').write_text('')
                source = sandboxed_bind_script(Path('/work'))
                source = source.replace('[ ! -c ', '[ ! -f ').replace('[ -c ', '[ -f ')
                (work / 'tools/bind_dev_nodes.sh').write_text(source)
            alias_bind = set()
            if aliases == '1':
                alias_bind.add('nvidia0')
            elif aliases == '2':
                alias_bind.update(('nvidia0', 'nvidia1'))
            for alias in sorted(alias_bind):
                if alias == 'nvidia0' and native_nodes:
                    continue
                minor = alias[len('nvidia'):]
                source_rel = f'nvidia-rs-rmapi-gpu{minor}'
                (work / 'dev').mkdir(exist_ok=True)
                source_path = work / 'dev' / source_rel
                if not source_path.exists():
                    source_path.write_text('node')
                (work / 'nodepolicy').mkdir(exist_ok=True)
                source_key = ('/dev/' + source_rel).replace('/', '_')
                alias_key = ('/dev/' + alias).replace('/', '_')
                source_policy = work / 'nodepolicy' / source_key
                alias_policy = work / 'nodepolicy' / alias_key
                if not source_policy.exists() and alias_policy.exists():
                    source_policy.write_text(alias_policy.read_text())
                elif not alias_policy.exists():
                    if source_policy.exists():
                        alias_policy.write_text(source_policy.read_text())
                    else:
                        source_policy.write_text('0:0:666\n')
                        alias_policy.write_text('0:0:666\n')
                if (work / 'nodeacl').is_dir():
                    source_acl = work / 'nodeacl' / source_key
                    alias_acl = work / 'nodeacl' / alias_key
                    if not source_acl.exists() and alias_acl.exists():
                        source_acl.write_text(alias_acl.read_text())
                    elif not alias_acl.exists() and source_acl.exists():
                        alias_acl.write_text(source_acl.read_text())
                dev_binds = [
                    (src, dst) for (src, dst) in dev_binds
                    if dst not in (f'/dev/{alias}', f'/dev/{source_rel}')
                ]
                dev_binds.append((str(source_path), f'/dev/{source_rel}'))
                dev_binds.append((str(source_path), f'/dev/{alias}'))
            if udev_rules_prior:
                rules_dir = work / 'etc/udev/rules.d'
                rules_dir.mkdir(parents=True)
                (rules_dir / '70-nvdriver.rules').write_text(udev_rules_prior)
            (work / 'hooks.sh').write_text(HOOKS)
            shutil.copyfile(ROOT / 'install.sh', work / 'install.sh')
            (work / 'tools').mkdir(exist_ok=True)
            shutil.copyfile(ROOT / 'tools/install_host_helpers.sh', work / 'tools/install_host_helpers.sh')
            command = [shutil.which('bwrap'), '--unshare-all', '--die-with-parent',
                       '--cap-drop', 'ALL', '--ro-bind', '/usr', '/usr',
                       '--symlink', 'usr/bin', '/bin', '--symlink', 'usr/sbin', '/sbin',
                       '--symlink', 'usr/lib', '/lib', '--symlink', 'usr/lib64', '/lib64',
                       '--dev', '/dev', '--proc', '/proc', '--tmpfs', '/tmp',
                       '--bind', str(work), '/work', '--bind', str(work / 'sys'), '/sys']
            if udev_rules_prior:
                command += ['--bind', str(work / 'etc/udev/rules.d'), '/etc/udev/rules.d']
            if real_bind_nodes == '1' and Path('/etc/alternatives').is_dir():
                # /usr/bin/awk is usually an /etc/alternatives symlink; the
                # sandbox binds /usr only, so keep that target reachable for
                # bind_dev_nodes.sh's mountinfo reads.
                command += ['--ro-bind', '/etc/alternatives', '/etc/alternatives']
            if native_nodes:
                command += ['--dev-bind', '/dev/null', '/dev/nvidia0']
            for src, dst in dev_binds:
                command += ['--dev-bind', src, dst]
            command += [
                       '--chdir', '/work', '--clearenv',
                       '--setenv', 'PATH', '/usr/bin:/bin',
                       '--setenv', 'BASH_ENV', '/work/hooks.sh',
                       '--setenv', 'KEEP_LOADED', keep_loaded,
                       '--setenv', 'FAIL_RMMOD', fail_rmmod,
                       '--setenv', 'FAIL_PREPARE', fail_prepare,
                       '--setenv', 'FAIL_UNBIND_ONCE', fail_unbind_once,
                       '--setenv', 'REBOOT_REQUIRED_BDF', reboot_bdf,
                       '--setenv', 'STICKY_BIND', sticky_bind,
                       '--setenv', 'PERSISTENCED_ACTIVE', persistenced_active,
                       '--setenv', 'ALIASES', aliases,
                       '--setenv', 'REBIND_DURING_SNAPSHOT', rebind_during_snapshot,
                       '--setenv', 'REBIND_AFTER_SNAPSHOT', rebind_after_snapshot,
                       '--setenv', 'REBIND_ON_ALIAS_UNMOUNT', rebind_on_alias_unmount,
                       '--setenv', 'REPLACE_LEGACY_ON_PREPARE', replace_legacy_on_prepare,
                       '--setenv', 'REPLACE_PREPARED_ON_UNBIND_CHECK',
                       replace_prepared_on_unbind_check,
                       '--setenv', 'REPLACE_LEGACY_ON_DETACH_CHECK',
                       replace_legacy_on_detach_check,
                       '--setenv', 'REPLACE_PREPARED_ON_UNBIND', replace_prepared_on_unbind,
                       '--setenv', 'REPLACE_LEGACY_ON_UNBIND', replace_legacy_on_unbind,
                       '--setenv', 'REPLACE_ON_FIRST_BIND', replace_on_first_bind,
                       '--setenv', 'REPLACE_AFTER_BIND', replace_after_bind,
                       '--setenv', 'REPLACE_ON_POST_BIND_MINOR',
                       replace_on_post_bind_minor,
                       '--setenv', 'FAIL_ALIAS_BIND', fail_alias_bind,
                       '--setenv', 'RECORD_BIND_BINDING', record_bind_binding,
                       '--setenv', 'FAIL_UNBIND_AFTER_EFFECT',
                       fail_unbind_after_effect,
                       '--setenv', 'REPLACE_NATIVE_BINDING',
                       replace_native_binding,
                       '--setenv', 'REAL_BIND_NODES', real_bind_nodes,
                       '--setenv', 'REPLACE_NATIVE_BINDING_ON_RECHECK',
                       replace_native_binding_on_recheck,
                       '--setenv', 'REPLACE_BEFORE_ALIAS_PREFLIGHT',
                       replace_before_alias_preflight,
                       '--setenv', 'BUILD_BRIDGES', '0',
                       '--setenv', 'CONFIGURE_UDEV', '0',
                       '--setenv', 'SKIP_VOLTA_FOREVER', '1',
                       '--setenv', 'EXTRACT_FIRMWARE', '0',
                       '--setenv', 'RECREATE_POLICY_NODES', recreate_policy_nodes,
                       '--setenv', 'NO_ACL_TOOLS', no_acl_tools,
                       '--setenv', 'FAIL_CHMOD', fail_chmod,
                       '--setenv', 'FAIL_BIND_WITH_DEVICE', fail_bind_with_device,
                       '--setenv', 'REPLACE_DRM_AFTER_LOCK', replace_drm_after_lock,
                       '--setenv', 'REPLACE_DRM_BEFORE_MODE', replace_drm_before_mode,
                       '--setenv', 'SWAP_MINOR_OWNER_AFTER_LOCK',
                       swap_minor_owner_after_lock,
                       '--setenv', 'SWAP_MINOR_OWNER_AFTER_CHOWN',
                       swap_minor_owner_after_chown,
                       '--setenv', 'FAIL_PERSISTENCED_SHOW', fail_persistenced_show,
                       '--setenv', 'FAIL_SNAPSHOT_ACL_WRITE', fail_snapshot_acl_write,
                       '--setenv', 'FAIL_SNAPSHOT_COMMIT', fail_snapshot_commit,
                       '--setenv', 'FAIL_BIND', fail_bind,
                       '--setenv', 'ENABLE_VFS_ON_UNBIND', enable_vfs_on_unbind,
                       '--setenv', 'PUBLISH_ALIAS_ON_BIND', publish_alias_on_bind,
                       '--setenv', 'REPLACE_RECOVERED_BINDING_ON_CHECK',
                       replace_recovered_binding_on_check,
                       '--setenv', 'FAIL_PERSISTENCED_START',
                       fail_persistenced_start,
                       '--setenv', 'FAIL_UDEV_SETTLE', fail_udev_settle,
                       '--setenv', 'UDEV_SETTLE_WIDENS', udev_settle_widens,
                       '--setenv', 'LOGS_UNREADABLE', logs_unreadable,
                       '--setenv', 'WRONG_MINOR_AFTER_BIND', wrong_minor_after_bind,
                       '--setenv', 'FAIL_RECOVERY_MARKER_PROBE', fail_recovery_marker_probe,
                       '--setenv', 'FAIL_RECOVERY_MARKER_PROBE_AFTER_MODPROBE',
                       fail_recovery_marker_probe_after_modprobe,
                       '--setenv', 'FAIL_UDEV_RELOAD', fail_udev_reload,
                       '--setenv', 'FAIL_UDEV_RELOAD_AFTER_FIRST',
                       fail_udev_reload_after_first,
                       '--setenv', 'FAIL_ALIAS_LIST', fail_alias_list,
                       '--setenv', 'CREATE_RECOVERY_MARKER_ON_MODPROBE',
                       create_recovery_marker_on_modprobe,
                       '--setenv', 'NVDRIVER_NODE_POLICY_STATE_DIR',
                       '/work/device-node-policy',
                       '--setenv', 'NVDRIVER_POLICY_LOCK', '/work/policy.lock']
            for name, value in (extra_env or {}).items():
                command += ['--setenv', name, value]
            before = ''
            after = ''
            if preexisting_recovery_rule:
                (work / 'preexisting-recovery.rules').write_text(preexisting_recovery_rule)
                before += ('mkdir -p /run/udev/rules.d /work/udev-rules && '
                           'cp /work/preexisting-recovery.rules '
                           '/run/udev/rules.d/99-nvdriver-recovery-lock.rules && '
                           'cp /work/preexisting-recovery.rules '
                           '/work/udev-rules/99-nvdriver-recovery-lock.rules && '
                           'mkdir -p /run/nvdriver && '
                           ': > /run/nvdriver/recovery-lock-installed; ')
            if preexisting_recovery_tag_rule:
                (work / 'preexisting-recovery-tag.rules').write_text(preexisting_recovery_tag_rule)
                before += ('mkdir -p /run/udev/rules.d /work/udev-rules && '
                           'cp /work/preexisting-recovery-tag.rules '
                           '/run/udev/rules.d/71-nvdriver-recovery-lock.rules && '
                           'cp /work/preexisting-recovery-tag.rules '
                           '/work/udev-rules/71-nvdriver-recovery-lock.rules && '
                           'mkdir -p /run/nvdriver && '
                           ': > /run/nvdriver/recovery-lock-installed; ')
            if preexisting_recovery_marker == '1':
                before += ('mkdir -p /run/nvdriver && '
                           ': > /run/nvdriver/recovery-lock-installed; ')
            if preexisting_recovery_marker == '1' or create_recovery_marker_on_modprobe == '1':
                after += ('if [ -e /run/nvdriver/recovery-lock-installed ]; then '
                          'echo recovery-marker:present >> /work/events; '
                          'else echo recovery-marker:absent >> /work/events; fi; ')
            if late_udev_after_exit == '1':
                after += 'deliver_pending_udev_add; '
            if before or after:
                command += [
                    '/bin/bash', '-c',
                    f'{before}/bin/bash /work/install.sh; rc=$?; {after}exit $rc',
                ]
            else:
                command += ['/bin/bash', '/work/install.sh']
            proc = subprocess.run(command, capture_output=True, text=True, timeout=15)
            events = (work / 'events').read_text().splitlines()
            self.assertFalse([e for e in events if e.startswith('unexpected:')],
                             proc.stderr + '\n' + '\n'.join(events))
            self.assertFalse((work / 'policy.lock').exists(), 'install.sh left its policy lock')
            if return_policy:
                states = {}
                acls = {}
                for path in sorted((work / 'nodepolicy').glob('*')):
                    states[path.name] = path.read_text().strip()
                acl_dir = work / 'nodeacl'
                if acl_dir.is_dir():
                    for path in sorted(acl_dir.glob('*')):
                        acls[path.name] = path.read_text()
                return proc, events, states, acls
            return proc, events

    def reset_work_except_snapshot(self, work):
        for entry in list(work.iterdir()):
            if entry.name in ('device-node-policy', 'persistenced-restart'):
                continue
            if entry.is_dir():
                shutil.rmtree(entry)
            else:
                entry.unlink()


    def test_binding_change_after_snapshot_aborts_before_preparation(self):
        proc, events = self.exercise(rebind_after_snapshot='1')
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: PCI binding changed since the rollback snapshot for '
            '0000:01:00.0. Retry installation.',
            proc.stderr,
        )
        self.assertFalse([e for e in events if e.startswith(('prepare:', 'unbind:', 'bind:'))])

    def test_binding_change_during_snapshot_aborts_before_teardown(self):
        proc, events = self.exercise(rebind_during_snapshot='1')
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: PCI binding changed while saving the rollback snapshot for '
            '0000:01:00.0. Retry installation.',
            proc.stderr,
        )
        self.assertFalse([e for e in events if e.startswith(('prepare:', 'unbind:', 'bind:'))])

    def test_binding_change_during_alias_teardown_aborts_before_preparation(self):
        proc, events = self.exercise(aliases='1', rebind_on_alias_unmount='1')
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'PCI binding changed since the rollback snapshot for '
            '0000:01:00.0. Retry installation.',
            proc.stderr,
        )
        self.assertIn('umount:/dev/nvidia0', events)
        # Rollback does not restore an alias over the replacement binding.
        self.assertIn(
            'PCI binding at 0000:01:00.0 changed since the rollback snapshot. '
            'Not restoring its saved minor or alias layout.',
            proc.stderr,
        )
        self.assertIn(
            'Leaving /dev/nvidia0 unmounted: the PCI binding at 0000:01:00.0 '
            'changed since the rollback snapshot.',
            proc.stderr,
        )
        self.assertFalse(any(e.startswith('alias-bind:') for e in events))
        self.assertFalse([e for e in events if e.startswith(('prepare:', 'unbind:', 'bind:'))])

    def test_legacy_binding_change_before_detach_aborts_and_keeps_replacement(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            legacy=('0000:01:00.0',),
            minors={'0000:01:00.0': 1, '0000:02:00.0': 0},
            replace_legacy_on_prepare='0000:02:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: PCI binding changed since the rollback snapshot for '
            '0000:01:00.0. Retry installation.',
            proc.stderr,
        )
        self.assertIn('prepare:0000:02:00.0', events)
        self.assertIn('unbind:0000:02:00.0', events)
        self.assertNotIn('unbind:0000:01:00.0', events)
        self.assertNotIn('bind:0000:01:00.0', events)

    def test_prepared_binding_change_before_unbind_aborts_and_keeps_replacement(self):
        proc, events = self.exercise(
            devices=('0000:02:00.0',),
            persistenced_active='1',
            replace_prepared_on_unbind_check='0000:02:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'PCI binding changed after removal preparation for 0000:02:00.0. '
            'A binding at this address may have received removal preparation '
            'and cannot start its runtime until it is unbound and rebound.',
            proc.stderr,
        )
        self.assertIn('prepare:0000:02:00.0', events)
        self.assertNotIn('unbind:0000:02:00.0', events)
        self.assertIn(
            'PCI binding at 0000:02:00.0 changed since the rollback snapshot. '
            'Not restoring its saved minor or alias layout.',
            proc.stderr,
        )
        self.assertNotIn('bind:0000:02:00.0', events)
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_prepared_device_change_during_unbind_does_not_restore_stale_layout(self):
        proc, events = self.exercise(
            devices=('0000:02:00.0',),
            persistenced_active='1',
            replace_prepared_on_unbind='0000:02:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: PCI device at 0000:02:00.0 changed while unbinding it. '
            'Retry installation.',
            proc.stderr,
        )
        self.assertIn('unbind:0000:02:00.0', events)
        self.assertIn(
            'PCI device at 0000:02:00.0 changed since the rollback snapshot. '
            'Not rebinding it with its saved minor or alias layout.',
            proc.stderr,
        )
        self.assertNotIn('bind:0000:02:00.0', events)
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_legacy_binding_change_before_detach_check_aborts_and_keeps_replacement(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            legacy=('0000:01:00.0',),
            minors={'0000:01:00.0': 1, '0000:02:00.0': 0},
            persistenced_active='1',
            replace_legacy_on_detach_check='0000:01:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: PCI binding changed since the rollback snapshot for '
            '0000:01:00.0. Retry installation.',
            proc.stderr,
        )
        self.assertIn('unbind:0000:02:00.0', events)
        self.assertNotIn('unbind:0000:01:00.0', events)
        self.assertNotIn('bind:0000:01:00.0', events)
        self.assertIn(
            'PCI binding at 0000:01:00.0 changed since the rollback snapshot. '
            'Not restoring its saved minor or alias layout.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_legacy_device_change_during_unbind_does_not_restore_stale_layout(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            legacy=('0000:01:00.0',),
            minors={'0000:01:00.0': 1, '0000:02:00.0': 0},
            persistenced_active='1',
            replace_legacy_on_unbind='0000:01:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: PCI device at 0000:01:00.0 changed while detaching it. '
            'Retry installation.',
            proc.stderr,
        )
        self.assertIn('unbind:0000:01:00.0', events)
        self.assertIn(
            'PCI device at 0000:01:00.0 changed since the rollback snapshot. '
            'Not rebinding it with its saved minor or alias layout.',
            proc.stderr,
        )
        self.assertNotIn('bind:0000:01:00.0', events)
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_does_not_restore_layout_over_a_replaced_binding(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            legacy=('0000:01:00.0',),
            minors={'0000:01:00.0': 1, '0000:02:00.0': 0},
            persistenced_active='1',
            replace_legacy_on_prepare='0000:02:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: PCI binding changed since the rollback snapshot for '
            '0000:01:00.0. Retry installation.',
            proc.stderr,
        )
        self.assertIn(
            'PCI binding at 0000:01:00.0 changed since the rollback snapshot. '
            'Not restoring its saved minor or alias layout.',
            proc.stderr,
        )
        self.assertNotIn('bind:0000:01:00.0', events)
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_does_not_bind_a_replacement_that_appears_before_a_retry(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            legacy=('0000:01:00.0',),
            minors={'0000:01:00.0': 0, '0000:02:00.0': 1},
            fail_unbind_once='0000:01:00.0',
            persistenced_active='1',
            replace_on_first_bind='0000:02:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertEqual(events.count('bind:0000:02:00.0'), 1)
        self.assertIn(
            'PCI device at 0000:02:00.0 changed since the rollback snapshot. Not binding it.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_rejects_a_replacement_bound_before_accepting_its_minor(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            legacy=('0000:01:00.0',),
            minors={'0000:01:00.0': 0, '0000:02:00.0': 1},
            fail_unbind_once='0000:01:00.0',
            persistenced_active='1',
            replace_after_bind='0000:02:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertEqual(events.count('bind:0000:02:00.0'), 1)
        self.assertIn(
            'PCI device at 0000:02:00.0 changed since the rollback snapshot while binding it. '
            'Not restoring its saved minor or alias layout.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_does_not_mount_aliases_after_the_bound_device_is_replaced(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            legacy=('0000:01:00.0',),
            minors={'0000:01:00.0': 0, '0000:02:00.0': 1},
            fail_unbind_once='0000:01:00.0',
            persistenced_active='1',
            aliases='1',
            replace_on_post_bind_minor='0000:01:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('bind:0000:02:00.0', events)
        self.assertIn(
            'Leaving /dev/nvidia0 unmounted: the PCI device at 0000:01:00.0 '
            'changed since the rollback snapshot.',
            proc.stderr,
        )
        self.assertFalse(any(e.startswith('alias-bind:') for e in events))

    def test_legacy_unbind_failure_after_effect_rebinds_the_original_device(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            legacy=('0000:01:00.0',),
            minors={'0000:01:00.0': 1, '0000:02:00.0': 0},
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('Could not detach 0000:01:00.0. Retry installation.', proc.stderr)
        self.assertIn('unbind:0000:01:00.0', events)
        self.assertIn('bind:0000:02:00.0', events)
        self.assertIn('bind:0000:01:00.0', events)
        self.assertIn('Rebound device 0000:01:00.0.', proc.stderr)

    def test_rollback_restarts_persistenced_when_native_binding_is_verified(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            native_nodes=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('Rebound device 0000:01:00.0.', proc.stderr)
        self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_rejects_native_successor_with_changed_binding_identity(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            native_nodes=True,
            replace_native_binding='0000:01:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('replace-native-binding:0000:01:00.0', events)
        self.assertIn(
            'Leaving /dev/nvidia0 unverified: the PCI binding at '
            '0000:01:00.0 changed since it was verified.',
            proc.stderr,
        )
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_pins_each_restored_gpu_alias_to_its_snapshotted_instance(self):
        proc, events = self.exercise(
            fail_prepare='1', persistenced_active='1', aliases='1',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        binds = [e for e in events if e.startswith('alias-bind:')]
        self.assertEqual(len(binds), 1, events)
        self.assertIn('--only nvidia0', binds[0])
        self.assertIn('--recover', binds[0])
        self.assertRegex(
            binds[0],
            r'--pin nvidia0=0000:01:00\.0,[0-9]+:[0-9]+,'
            r'0x10de:0x1b06:0x10de:0x1040,0$',
        )

    def test_rollback_restores_two_saved_gpu_aliases_with_one_pin_flag_each(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            minors={'0000:01:00.0': 1, '0000:02:00.0': 0},
            fail_prepare='1', persistenced_active='1', aliases='2',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        binds = [e for e in events if e.startswith('alias-bind:')]
        self.assertEqual(len(binds), 1, events)
        self.assertIn('--only nvidia0 nvidia1', binds[0])
        self.assertRegex(
            binds[0],
            r'--pin nvidia0=0000:02:00\.0,[0-9]+:[0-9]+,'
            r'0x10de:0x1b06:0x10de:0x1040,0 '
            r'--pin nvidia1=0000:01:00\.0,[0-9]+:[0-9]+,'
            r'0x10de:0x1b06:0x10de:0x1040,1$',
        )

    def test_rollback_alias_pin_uses_the_verified_rebound_binding(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0', '0000:02:00.0'),
            legacy=('0000:01:00.0',),
            minors={'0000:01:00.0': 1, '0000:02:00.0': 0},
            fail_unbind_once='0000:01:00.0',
            persistenced_active='1',
            aliases='1',
            record_bind_binding='1',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        rebound = {}
        for event in events:
            match = re.fullmatch(
                r'bound-binding:([0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]):([0-9]+:[0-9]+)',
                event,
            )
            if match:
                rebound[match.group(1)] = match.group(2)
        self.assertIn('0000:02:00.0', rebound, events)
        binds = [e for e in events if e.startswith('alias-bind:')]
        self.assertEqual(len(binds), 1, events)
        expected_pin = (
            f"--pin nvidia0=0000:02:00.0,{rebound['0000:02:00.0']},"
            '0x10de:0x1b06:0x10de:0x1040,0'
        )
        self.assertIn(expected_pin, binds[0])

    def test_rollback_leaves_persistenced_stopped_when_pinned_alias_bind_fails(self):
        proc, events = self.exercise(
            fail_prepare='1', persistenced_active='1', aliases='1',
            fail_alias_bind='1',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not restore the previous /dev/nvidia device aliases.',
            proc.stderr,
        )
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_restores_alias_without_procfs_page_and_restarts_persistenced(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0',),
            aliases='1',
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            real_bind_nodes='1',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('Rebound device 0000:01:00.0.', proc.stderr)
        self.assertNotIn('could not verify rollback restoration', proc.stderr)
        preflights = [e for e in events if e.startswith('check-bind:')]
        binds = [e for e in events if e.startswith('alias-bind:')]
        self.assertEqual(len(preflights), 1, events)
        self.assertEqual(len(binds), 1, events)
        pre_pin = re.search(r'--pin nvidia0=([^ ]+)', preflights[0])
        bind_pin = re.search(r'--pin nvidia0=([^ ]+)', binds[0])
        self.assertIsNotNone(pre_pin, preflights[0])
        self.assertIsNotNone(bind_pin, binds[0])
        pre_fields = pre_pin.group(1).split(',')
        bind_fields = bind_pin.group(1).split(',')
        self.assertEqual(len(pre_fields), 4)
        self.assertEqual(len(bind_fields), 4)
        # Both checks verify the same PCI device identity and minor; the
        # rollback pin carries the rebound binding inode.
        self.assertEqual((pre_fields[0], pre_fields[2], pre_fields[3]),
                         (bind_fields[0], bind_fields[2], bind_fields[3]))
        self.assertEqual(bind_fields[2], '0x10de:0x1b06:0x10de:0x1040')
        self.assertEqual(bind_fields[3], '0')
        self.assertIn('mount:--bind /work/dev/nvidia-rs-rmapi-gpu0 /work/dev/nvidia0', events)
        self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_alias_preflight_rejects_changed_binding_before_teardown(self):
        proc, events = self.exercise(
            aliases='1',
            real_bind_nodes='1',
            replace_before_alias_preflight='0000:01:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('replace-alias-preflight:0000:01:00.0', events)
        self.assertIn(
            'refusing nvidia0: PCI binding at 0000:01:00.0 changed since the rollback snapshot',
            proc.stderr,
        )
        self.assertIn(
            'ABORT: could not verify rollback restoration of the mounted /dev/nvidia aliases.',
            proc.stderr,
        )
        self.assertFalse([e for e in events if e.startswith(('umount:', 'prepare:', 'unbind:', 'bind:'))])

    def test_rollback_restarts_persistenced_after_recovery_rule_cleanup(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                preexisting_recovery_marker='1',
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            reloads = [i for i, e in enumerate(events)
                       if e == 'udevadm:control --reload-rules']
            starts = [i for i, e in enumerate(events)
                      if e == 'systemctl:start nvidia-persistenced']
            self.assertTrue(reloads, events)
            self.assertTrue(starts, events)
            self.assertLess(reloads[-1], starts[0], events)
            self.assertIn('recovery-marker:absent', events)
            self.assertFalse((work / 'persistenced-restart').exists())

    def test_rollback_keeps_persistenced_stopped_when_recovery_rule_cleanup_fails(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, _, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                preexisting_recovery_marker='1',
                fail_udev_reload='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'keep the recovery record for a retry.',
                proc.stderr,
            )
            self.assertIn(
                'Leaving nvidia-persistenced stopped until the device nodes are restored.',
                proc.stderr,
            )
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.assertIn('recovery-marker:present', events)

    def test_rollback_rechecks_native_binding_before_restarting_persistenced(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            native_nodes=True,
            replace_native_binding_on_recheck='0000:01:00.0',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('replace-native-binding:0000:01:00.0', events)
        self.assertIn(
            'Leaving /dev/nvidia0 unverified: the PCI binding at '
            '0000:01:00.0 changed since it was verified.',
            proc.stderr,
        )
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_waits_for_udev_after_rebind_before_final_replay(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        settle = 'udevadm:settle --timeout=30'
        self.assertIn(settle, events)
        self.assertLess(events.index('bind:0000:01:00.0'), events.index(settle))
        chmods = [i for i, e in enumerate(events)
                  if e == 'chmod:600 /dev/nvidia-rs-rmapi-gpu0']
        self.assertTrue(chmods)
        # The recovery udev rule withholds widening, so the saved policy is
        # applied before the udev wait and remains in place afterwards.
        self.assertLess(chmods[0], events.index(settle))
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')

    def test_rollback_bind_restricts_node_creation_before_exposing_gpu_nodes(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                recovery_device_mode='438',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            bind_index = events.index('bind:0000:01:00.0')
            self.assertIn('bind-device-mode:0', events)
            self.assertEqual(events.index('bind-device-mode:0'), bind_index + 1)
            recovery_reloads = [
                i for i, e in enumerate(events)
                if e == 'udevadm:control --reload-rules' and i < bind_index
            ]
            self.assertTrue(
                recovery_reloads,
                'the restrictive recovery udev rule must load before the bind',
            )
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertEqual(
                (work / 'sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode')
                .read_text().strip(),
                '438',
            )

    def test_retained_recovery_bind_restricts_node_creation_before_exposing_gpu(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            identity = '0x10de:0x1b06:0x10de:0x1040'
            (snapshot_dir / 'snapshot').write_text(
                'version|1\n'
                f'/dev/nvidia-rs-rmapi-gpu0|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||0000:01:00.0|{identity}\n'
                f'binding|0000:01:00.0|0|{identity}\n'
            )
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                fail_snapshot_commit='1',
                persistenced_active='1',
                aliases='0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                recovery_device_mode='438',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            bind_index = events.index('bind:0000:01:00.0')
            self.assertIn('bind-device-mode:0', events)
            self.assertEqual(events.index('bind-device-mode:0'), bind_index + 1)
            recovery_reloads = [
                i for i, e in enumerate(events)
                if e == 'udevadm:control --reload-rules' and i < bind_index
            ]
            self.assertTrue(
                recovery_reloads,
                'the restrictive recovery udev rule must load before the bind',
            )
            # The failed retry keeps the saved policy in place but locks the
            # mode on exit.
            self.assertEqual(
                states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:0000')

    def test_rollback_fails_closed_when_udev_settle_fails(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                fail_udev_settle='1',
                udev_settle_widens='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'Could not wait for udev to process the restored device nodes.',
                proc.stderr,
            )
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            # The failed settle leaves the queued add event unconfirmed: the saved
            # policy is not replayed and the recreated node stays locked down.
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:0000')
            settle = events.index('udevadm:settle --timeout=30')
            chmods = [(i, e) for i, e in enumerate(events) if e.startswith('chmod:')]
            self.assertTrue(any(i > settle and e == 'chmod:0000 /dev/nvidia-rs-rmapi-gpu0'
                                for i, e in chmods), events)
            self.assertFalse(any(i > settle and e == 'chmod:600 /dev/nvidia-rs-rmapi-gpu0'
                                 for i, e in chmods), events)
            # The snapshot remains for the retry to complete recovery.
            self.assertTrue((work / 'device-node-policy' / 'snapshot').is_file())

    def test_retry_does_not_restrict_a_retained_drm_node_of_another_gpu(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                fail_bind='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'dri/card0': ('0', '44', '660')},
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            committed = snapshot.read_text()
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                fail_snapshot_commit='1',
                persistenced_active='1',
                policy_nodes={'dri/card0': ('0', '44', '660')},
                drm_bdf='0000:03:00.0',
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('bind:0000:01:00.0', events)
            self.assertIn(
                'Leaving the device-node policy for /dev/dri/card0 unchanged: '
                'its device association changed.',
                proc.stderr,
            )
            self.assertNotIn('chmod:0000 /dev/dri/card0', events)
            self.assertEqual(states['_dev_dri_card0'], '0:0:666')
            self.assertEqual(snapshot.read_text(), committed)

    def test_rollback_restores_restricted_device_node_policy(self):
        policy_nodes = {
            'nvidia0': ('1000', '1001', '600'),
            'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
            'nvidia-rs-rmapi-ctl': ('0', '0', '660'),
            'nvidia-rs-uvm': ('0', '44', '640'),
        }
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            native_nodes=True,
            policy_nodes=policy_nodes,
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('Rebound device 0000:01:00.0.', proc.stderr)
        self.assertIn('recreate-policy-nodes', events)
        self.assertEqual(states['_dev_nvidia0'], '1000:1001:600')
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
        self.assertEqual(states['_dev_nvidia-rs-rmapi-ctl'], '0:0:660')
        self.assertEqual(states['_dev_nvidia-rs-uvm'], '0:44:640')
        self.assertIn('chown:1000:1001 /dev/nvidia0', events)
        self.assertIn('chmod:600 /dev/nvidia0', events)
        self.assertIn('chown:1000:1001 /dev/nvidia-rs-rmapi-gpu0', events)
        self.assertIn('chmod:600 /dev/nvidia-rs-rmapi-gpu0', events)
        self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_recovery_marker_probe_failure_still_reloads_and_preserves_marker(self):
        proc, events = self.exercise(
            preexisting_recovery_marker='1',
            fail_recovery_marker_probe='1',
            extra_env={'CONFIGURE_MODPROBE': '0', 'CONFIGURE_UDEV': '0',
                       'BIND_DEV_NODES': '0'},
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: could not remove the temporary recovery udev rule before loading nvidia_rs.',
            proc.stderr,
        )
        self.assertIn('udevadm:control --reload-rules', events)
        self.assertIn('recovery-marker:present', events)
        self.assertFalse([e for e in events if e.startswith('modprobe:')])

    def test_recovery_marker_probe_failure_after_verified_install_warns_and_preserves_marker(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            module_dir = work / 'sys/module/nvidia_rs'
            module_dir.mkdir(parents=True)
            (module_dir / 'srcversion').write_text('fixture\n')
            proc, events = self.exercise(
                create_recovery_marker_on_modprobe='1',
                fail_recovery_marker_probe='1',
                fail_recovery_marker_probe_after_modprobe='1',
                extra_env={'CONFIGURE_MODPROBE': '0', 'CONFIGURE_UDEV': '0',
                           'BIND_DEV_NODES': '0'},
                work_dir=work,
            )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn(
            'WARN: could not remove the temporary recovery udev rule after verified installation.',
            proc.stderr,
        )
        self.assertIn('udevadm:control --reload-rules', events)
        self.assertIn('recovery-marker:present', events)

    def test_recovery_marker_is_kept_when_udev_reload_fails(self):
        proc, events = self.exercise(
            preexisting_recovery_marker='1',
            fail_udev_reload='1',
            extra_env={'CONFIGURE_MODPROBE': '0', 'CONFIGURE_UDEV': '0',
                       'BIND_DEV_NODES': '0'},
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'keep the recovery record for a retry.',
            proc.stderr,
        )
        self.assertIn('recovery-marker:present', events)
        self.assertNotIn('modprobe:nvidia_rs', events)

    def test_recovery_marker_is_cleared_after_reload_succeeds(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            module_dir = work / 'sys/module/nvidia_rs'
            module_dir.mkdir(parents=True)
            (module_dir / 'srcversion').write_text('fixture\n')
            proc, events = self.exercise(
                preexisting_recovery_marker='1',
                extra_env={'CONFIGURE_MODPROBE': '0', 'CONFIGURE_UDEV': '0',
                           'BIND_DEV_NODES': '0'},
                work_dir=work,
            )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn('udevadm:control --reload-rules', events)
        self.assertIn('recovery-marker:absent', events)

    def test_recovery_lock_rule_scopes_native_compat_misc_and_drm_nodes(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                native_nodes=True,
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-ctl': ('0', '0', '660'),
                    'nvidia-rs-uvm': ('0', '44', '640'),
                    'dri/card0': ('0', '44', '660'),
                },
                recreate_policy_nodes='1',
                fail_udev_settle='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            rules_dir = work / 'udev-rules'
            rules = (rules_dir / '99-nvdriver-recovery-lock.rules').read_text().splitlines()
            self.assertIn(
                'SUBSYSTEM=="nvidia-rs-compat", KERNEL=="nvidia0", '
                'DEVPATH=="*/0000:01:00.0/*", MODE="0000"',
                rules,
            )
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-rmapi-gpu0", MODE="0000"',
                rules,
            )
            self.assertNotIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia0", MODE="0000"',
                rules,
            )
            self.assertIn(
                'SUBSYSTEM=="drm", KERNEL=="card0", '
                'DEVPATH=="*/0000:01:00.0/*", MODE="0000", TAG-="uaccess"',
                rules,
            )
            tag_rules = (rules_dir / '71-nvdriver-recovery-lock.rules').read_text().splitlines()
            self.assertIn(
                'SUBSYSTEM=="drm", KERNEL=="card0", '
                'DEVPATH=="*/0000:01:00.0/*", MODE="0000", TAG-="uaccess"',
                tag_rules,
            )
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-rmapi-ctl", MODE="0000"',
                rules,
            )
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-uvm", MODE="0000"',
                rules,
            )
            self.assertIn(
                'SUBSYSTEM=="nvidia-rs-compat", KERNEL=="nvidia-rs-uvm", '
                'MODE="0000"',
                rules,
            )

    def test_recovery_lock_rule_withholds_drm_active_seat_uaccess(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, acls = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'dri/card0': ('0', '44', '660')},
                recreate_policy_nodes='1',
                fail_udev_settle='1',
                late_udev_after_exit='1',
                extra_env={'ACTIVE_SEAT_UACCESS': '1'},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            rules_dir = work / 'udev-rules'
            late_rules = (
                rules_dir / '99-nvdriver-recovery-lock.rules'
            ).read_text().splitlines()
            tag_rules = (
                rules_dir / '71-nvdriver-recovery-lock.rules'
            ).read_text().splitlines()
            expected = (
                'SUBSYSTEM=="drm", KERNEL=="card0", '
                'DEVPATH=="*/0000:01:00.0/*", MODE="0000", TAG-="uaccess"'
            )
            self.assertIn(expected, late_rules)
            self.assertIn(expected, tag_rules)
            # The PCI-scoped tag removal must sort after the managed 70 rule
            # and before systemd's 73-seat-late rule that queues the uaccess
            # builtin; the 99 rule still retains the mode restriction.
            self.assertLess('70-nvdriver.rules', '71-nvdriver-recovery-lock.rules')
            self.assertLess('71-nvdriver-recovery-lock.rules', '73-seat-late.rules')
            self.assertTrue(any('MODE="0000"' in rule for rule in late_rules))
            self.assertIn('udevadm:late-add', events)
            self.assertEqual(states['_dev_dri_card0'], '0:44:0000')
            self.assertNotIn('_dev_dri_card0', acls)
            self.assertNotIn('active-seat-acl:card0', events)

    def test_recovery_lock_rule_withholds_shared_modeset_widening(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                    'nvidia-rs-modeset': ('0', '44', '660'),
                },
                recreate_policy_nodes='1',
                fail_udev_settle='1',
                late_udev_after_exit='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            rules = (
                work / 'udev-rules' / '99-nvdriver-recovery-lock.rules'
            ).read_text().splitlines()
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-modeset", MODE="0000"',
                rules,
            )
            self.assertIn(
                'SUBSYSTEM=="nvidia-rs-compat", KERNEL=="nvidia-rs-modeset", '
                'MODE="0000"',
                rules,
            )
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-rmapi-gpu0", MODE="0000"',
                rules,
            )
            self.assertIn('udevadm:late-add', events)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:0000')
            self.assertEqual(states['_dev_nvidia-rs-modeset'], '0:44:0000')

    def test_companion_reload_restricts_shared_node_creation_before_reload(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                companion_modules=('nvidia_rs_modeset',),
                fail_rmmod='nvidia_rs',
                persistenced_active='1',
                policy_nodes={
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                    'nvidia-rs-modeset': ('0', '44', '600'),
                },
                recreate_policy_nodes='1',
                recovery_device_mode='438',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            insmod = events.index('insmod:nvidia_rs_modeset')
            self.assertLess(events.index('rmmod:nvidia_rs_modeset'), insmod)
            self.assertLess(events.index('rmmod:nvidia_rs'), insmod)
            self.assertIn('modeset-creation:600:lock-present', events)
            self.assertIn('modeset-policy:0:0:600', events)
            reloads = [i for i, e in enumerate(events)
                       if e == 'udevadm:control --reload-rules' and i < insmod]
            self.assertTrue(
                reloads,
                'the restrictive recovery udev rule must load before the '
                'companion reload',
            )
            self.assertEqual(states['_dev_nvidia-rs-modeset'], '0:44:600')
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertEqual(
                (work / 'sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode')
                .read_text().strip(),
                '438',
            )
            self.assertFalse(
                (work / 'udev-rules' / '99-nvdriver-recovery-lock.rules').exists()
            )
            chmods = [i for i, e in enumerate(events)
                      if e == 'chmod:600 /dev/nvidia-rs-modeset']
            self.assertTrue(chmods)
            all_reloads = [i for i, e in enumerate(events)
                           if e == 'udevadm:control --reload-rules']
            self.assertLess(chmods[0], all_reloads[-1])

    def test_companion_reload_refused_when_shared_node_udev_lock_fails(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                companion_modules=('nvidia_rs_modeset',),
                fail_rmmod='nvidia_rs',
                fail_udev_reload='1',
                policy_nodes={
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                    'nvidia-rs-modeset': ('0', '44', '600'),
                },
                recreate_policy_nodes='1',
                recovery_device_mode='438',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertNotIn('insmod:nvidia_rs_modeset', events)
            self.assertIn(
                'Could not lock shared device nodes with the temporary '
                'recovery udev rule before reloading nvidia_rs_modeset while '
                'restoring the old driver.',
                proc.stderr,
            )
            self.assertEqual(
                (work / 'sys/module/nvidia_rs/parameters/NVreg_DeviceFileMode')
                .read_text().strip(),
                '0',
            )
            rules = (
                work / 'udev-rules' / '99-nvdriver-recovery-lock.rules'
            ).read_text().splitlines()
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-modeset", MODE="0000"',
                rules,
            )

    def test_companion_reload_refused_when_device_creation_restriction_fails(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                companion_modules=('nvidia_rs_modeset',),
                fail_rmmod='nvidia_rs',
                recovery_device_mode_unreadable='1',
                policy_nodes={
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                    'nvidia-rs-modeset': ('0', '44', '600'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertNotIn('insmod:nvidia_rs_modeset', events)
            self.assertIn(
                'Could not restrict device-node creation before reloading '
                'nvidia_rs_modeset while restoring the old driver.',
                proc.stderr,
            )
            rules = (
                work / 'udev-rules' / '99-nvdriver-recovery-lock.rules'
            ).read_text().splitlines()
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-modeset", MODE="0000"',
                rules,
            )

    def test_retry_preserves_inherited_recovery_rule_scope_and_relocks_gpu_nodes(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                    'nvidia-rs-modeset': ('0', '44', '660'),
                },
                recreate_policy_nodes='1',
                fail_udev_settle='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            rules_dir = work / 'udev-rules'
            prior_rule = (
                rules_dir / '99-nvdriver-recovery-lock.rules'
            ).read_text()
            prior_tag_rule = ''
            if (rules_dir / '71-nvdriver-recovery-lock.rules').exists():
                prior_tag_rule = (
                    rules_dir / '71-nvdriver-recovery-lock.rules'
                ).read_text()
            self.assertIn(
                'SUBSYSTEM=="nvidia-rs-compat", KERNEL=="nvidia0", '
                'DEVPATH=="*/0000:01:00.0/*", MODE="0000"',
                prior_rule,
            )
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-modeset", MODE="0000"',
                prior_rule,
            )
            self.assertTrue((work / 'device-node-policy' / 'snapshot').is_file())
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                fail_prepare='1',
                preexisting_recovery_rule=prior_rule,
                preexisting_recovery_tag_rule=prior_tag_rule,
                policy_nodes={
                    'nvidia0': ('0', '0', '666'),
                    'nvidia-rs-rmapi-gpu0': ('0', '0', '666'),
                    'nvidia-rs-modeset': ('0', '0', '666'),
                },
                fail_udev_settle='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertNotIn('bind:0000:01:00.0', events)
            rules = (
                work / 'udev-rules' / '99-nvdriver-recovery-lock.rules'
            ).read_text().splitlines()
            self.assertIn(
                'SUBSYSTEM=="nvidia-rs-compat", KERNEL=="nvidia0", '
                'DEVPATH=="*/0000:01:00.0/*", MODE="0000"',
                rules,
            )
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-rmapi-gpu0", MODE="0000"',
                rules,
            )
            self.assertIn(
                'SUBSYSTEM=="misc", KERNEL=="nvidia-rs-modeset", MODE="0000"',
                rules,
            )
            self.assertTrue(states['_dev_nvidia0'].endswith(':0000'))
            self.assertTrue(
                states['_dev_nvidia-rs-rmapi-gpu0'].endswith(':0000')
            )
            self.assertTrue(states['_dev_nvidia-rs-modeset'].endswith(':0000'))

    def test_retry_relocks_inherited_gpu_nodes_without_shared_rule_entries(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                fail_udev_settle='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            rules_dir = work / 'udev-rules'
            prior_rule = (
                rules_dir / '99-nvdriver-recovery-lock.rules'
            ).read_text()
            prior_tag_rule = ''
            if (rules_dir / '71-nvdriver-recovery-lock.rules').exists():
                prior_tag_rule = (
                    rules_dir / '71-nvdriver-recovery-lock.rules'
                ).read_text()
            self.assertIn(
                'SUBSYSTEM=="nvidia-rs-compat", KERNEL=="nvidia0", '
                'DEVPATH=="*/0000:01:00.0/*", MODE="0000"',
                prior_rule,
            )
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                fail_prepare='1',
                preexisting_recovery_rule=prior_rule,
                preexisting_recovery_tag_rule=prior_tag_rule,
                policy_nodes={
                    'nvidia0': ('0', '0', '666'),
                    'nvidia-rs-rmapi-gpu0': ('0', '0', '666'),
                },
                fail_udev_settle='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertNotIn('bind:0000:01:00.0', events)
            self.assertIn('chmod:0000 /dev/nvidia0', events)
            self.assertIn('chmod:0000 /dev/nvidia-rs-rmapi-gpu0', events)
            self.assertTrue(states['_dev_nvidia0'].endswith(':0000'))
            self.assertTrue(
                states['_dev_nvidia-rs-rmapi-gpu0'].endswith(':0000')
            )

    def test_alias_publication_settles_udev_before_final_policy_replay(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                fail_prepare='1',
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                late_udev_after_exit='1',
                extra_env={'ALIAS_BIND_QUEUES_UDEV': '1'},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            alias_bind = next(
                i for i, e in enumerate(events) if e.startswith('alias-bind:'))
            settles = [i for i, e in enumerate(events)
                       if e == 'udevadm:settle --timeout=30']
            self.assertTrue(any(i > alias_bind for i in settles), events)
            self.assertNotIn('udevadm:late-add', events)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertEqual(states['_dev_nvidia0'], '1000:1001:600')

    def test_rollback_restores_drm_device_node_policy(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'dri/card0': ('0', '44', '660')},
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('Rebound device 0000:01:00.0.', proc.stderr)
        self.assertEqual(states['_dev_dri_card0'], '0:44:660')
        self.assertIn('chmod:660 /dev/dri/card0', events)
        self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_keeps_default_device_node_policy(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            native_nodes=True,
            policy_nodes={
                'nvidia0': ('0', '0', '666'),
                'nvidia-rs-rmapi-gpu0': ('0', '0', '666'),
            },
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('Rebound device 0000:01:00.0.', proc.stderr)
        self.assertEqual(states['_dev_nvidia0'], '0:0:666')
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:666')
        self.assertFalse([e for e in events if e.startswith(('chown:', 'chmod:', 'setfacl:'))])
        self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_restores_extended_acl_when_tools_are_available(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        proc, events, states, acls = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('0', '0', '640')},
            policy_acls={'nvidia-rs-rmapi-gpu0': acl_text},
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:640')
        self.assertEqual(acls['_dev_nvidia-rs-rmapi-gpu0'], acl_text)
        self.assertTrue(any(e.startswith('setfacl:') for e in events))
        self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_fails_closed_when_acl_tools_are_unavailable(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        proc, events, states, acls = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('0', '0', '640')},
            policy_acls={'nvidia-rs-rmapi-gpu0': acl_text},
            recreate_policy_nodes='1',
            no_acl_tools='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        # The snapshot now aborts before teardown when an extended ACL cannot
        # be saved: no node is relocked or recreated, and persistenced is left
        # stopped with the original node untouched.
        self.assertIn(
            'extended ACL on /dev/nvidia-rs-rmapi-gpu0 cannot be saved without getfacl.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)
        self.assertFalse([e for e in events if e.startswith('setfacl:')])
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:640')
        # Untouched: the original ACL remains on the node since nothing ran.
        self.assertEqual(acls['_dev_nvidia-rs-rmapi-gpu0'], acl_text)

    def test_rollback_fails_closed_when_node_policy_cannot_be_restored(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
            recreate_policy_nodes='1',
            fail_chmod='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not restore the device-node mode for /dev/nvidia-rs-rmapi-gpu0.',
            proc.stderr,
        )
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:0000')

    def test_rollback_accepts_short_octal_node_modes(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={
                'nvidia-rs-rmapi-ctl': ('0', '0', '60'),
                'nvidia-rs-uvm': ('0', '44', '660'),
                'nvidia-rs-rmapi-gpu0': ('0', '0', '0'),
                'nvidia-rs-modeset': ('0', '0', '7'),
            },
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertEqual(states['_dev_nvidia-rs-rmapi-ctl'], '0:0:60')
        self.assertEqual(states['_dev_nvidia-rs-uvm'], '0:44:660')
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:0')
        self.assertEqual(states['_dev_nvidia-rs-modeset'], '0:0:7')
        self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_relocks_when_saved_acl_mode_restore_fails(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '640')},
            policy_acls={'nvidia-rs-rmapi-gpu0': acl_text},
            recreate_policy_nodes='1',
            fail_chmod='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not restore the device-node mode for /dev/nvidia-rs-rmapi-gpu0.',
            proc.stderr,
        )
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:0000')
        failed = events.index('chmod:640 /dev/nvidia-rs-rmapi-gpu0')
        relock = events.index('chmod:0000 /dev/nvidia-rs-rmapi-gpu0', failed)
        self.assertLess(failed, relock)

    def test_failed_node_policy_replay_keeps_persistent_snapshot(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '640')},
                policy_acls={'nvidia-rs-rmapi-gpu0': acl_text},
                recreate_policy_nodes='1',
                fail_chmod='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:0000')
            snapshot_dir = work / 'device-node-policy'
            self.assertEqual(snapshot_dir.stat().st_mode & 0o777, 0o700)
            snapshot = snapshot_dir / 'snapshot'
            self.assertEqual(snapshot.stat().st_mode & 0o777, 0o600)
            self.assertIn(
                '/dev/nvidia-rs-rmapi-gpu0|1000:1001:640|saved|node-acl.a.1|'
                '/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||'
                '0000:01:00.0|0x10de:0x1b06:0x10de:0x1040',
                snapshot.read_text(),
            )
            self.assertEqual(
                (snapshot_dir / 'node-acl.a.1').read_text(),
                acl_text,
            )

    def test_retry_restores_original_node_policy_from_persistent_snapshot(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '640')},
                policy_acls={'nvidia-rs-rmapi-gpu0': acl_text},
                recreate_policy_nodes='1',
                fail_chmod='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertTrue((work / 'device-node-policy' / 'snapshot').is_file())
            self.reset_work_except_snapshot(work)
            proc, events, states, acls = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:640')
            self.assertEqual(acls['_dev_nvidia-rs-rmapi-gpu0'], acl_text)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())

    def test_retry_preserves_inherited_snapshot_on_pre_teardown_abort(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '640')},
                policy_acls={'nvidia-rs-rmapi-gpu0': acl_text},
                recreate_policy_nodes='1',
                fail_chmod='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot_dir = work / 'device-node-policy'
            snapshot = snapshot_dir / 'snapshot'
            self.assertIn('|saved|node-acl.a.1|', snapshot.read_text())
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                fail_persistenced_show='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: cannot read the nvidia-persistenced state before device teardown.',
                proc.stderr,
            )
            self.assertFalse(
                [e for e in events if e.startswith(('prepare:', 'unbind:', 'bind:'))]
            )
            self.assertIn(
                '/dev/nvidia-rs-rmapi-gpu0|1000:1001:640|saved|node-acl.b.1|'
                '/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||'
                '0000:01:00.0|0x10de:0x1b06:0x10de:0x1040',
                snapshot.read_text(),
            )
            self.assertEqual((snapshot_dir / 'node-acl.b.1').read_text(), acl_text)
            self.assertFalse((snapshot_dir / 'node-acl.a.1').exists())
            self.reset_work_except_snapshot(work)
            proc, events, states, acls = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:640')
            self.assertEqual(acls['_dev_nvidia-rs-rmapi-gpu0'], acl_text)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())

    def test_interrupted_retry_keeps_committed_acl_and_snapshot(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '640')},
                policy_acls={'nvidia-rs-rmapi-gpu0': acl_text},
                recreate_policy_nodes='1',
                fail_chmod='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot_dir = work / 'device-node-policy'
            snapshot = snapshot_dir / 'snapshot'
            committed = snapshot.read_text()
            self.assertIn('|saved|node-acl.a.1|', committed)
            self.assertEqual((snapshot_dir / 'node-acl.a.1').read_text(), acl_text)
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                fail_snapshot_acl_write='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: could not save the device-node ACL snapshot for '
                '/dev/nvidia-rs-rmapi-gpu0.',
                proc.stderr,
            )
            self.assertEqual(snapshot.read_text(), committed)
            self.assertEqual((snapshot_dir / 'node-acl.a.1').read_text(), acl_text)
            self.assertFalse(
                [e for e in events if e.startswith(('prepare:', 'unbind:', 'bind:'))]
            )
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                fail_snapshot_commit='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: could not save the device-node policy snapshot.',
                proc.stderr,
            )
            self.assertEqual(snapshot.read_text(), committed)
            self.assertEqual((snapshot_dir / 'node-acl.a.1').read_text(), acl_text)
            self.reset_work_except_snapshot(work)
            proc, events, states, acls = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:640')
            self.assertEqual(acls['_dev_nvidia-rs-rmapi-gpu0'], acl_text)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())

    def test_retry_does_not_replay_policy_onto_replaced_pci_device(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '640')},
                policy_acls={'nvidia-rs-rmapi-gpu0': acl_text},
                recreate_policy_nodes='1',
                fail_chmod='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.reset_work_except_snapshot(work)
            proc, events, states, acls = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('0', '0', '666')},
                pci_attributes={
                    '0000:01:00.0': ('0x10de', '0x1b80', '0x10de', '0x1041'),
                },
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: the retained device-node policy for '
                '/dev/nvidia-rs-rmapi-gpu0 no longer matches the PCI device '
                'at 0000:01:00.0.',
                proc.stderr,
            )
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:666')
            self.assertFalse(
                [e for e in events if e.startswith(('chown:', 'chmod:', 'setfacl:'))]
            )
            self.assertFalse(
                [e for e in events
                 if e.startswith(('prepare:', 'unbind:', 'bind:'))]
            )
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.assertIn(
                '|0000:01:00.0|0x10de:0x1b06:0x10de:0x1040',
                (work / 'device-node-policy' / 'snapshot').read_text(),
            )

    def test_retry_aborts_when_retained_snapshot_cannot_be_loaded(self):
        retained_cases = (
            '/dev/nvidia-rs-rmapi-gpu0|1000:1001:640|none|-|'
            '/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0|||\n',
            '/dev/nvidia-rs-rmapi-gpu0|1000:1001:640|saved|node-acl.a.1|'
            '/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0|'
            '0000:01:00.0|0x10de:0x1b06:0x10de:0x1040\n',
        )
        for retained in retained_cases:
            with self.subTest(retained=retained):
                with tempfile.TemporaryDirectory() as td:
                    work = Path(td)
                    snapshot_dir = work / 'device-node-policy'
                    snapshot_dir.mkdir()
                    snapshot = snapshot_dir / 'snapshot'
                    snapshot.write_text(retained)
                    proc, events, states, _ = self.exercise(
                        devices=('0000:01:00.0',),
                        legacy=('0000:01:00.0',),
                        persistenced_active='1',
                        policy_nodes={'nvidia-rs-rmapi-gpu0': ('0', '0', '666')},
                        return_policy=True,
                        work_dir=work,
                    )
                    self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                    self.assertIn(
                        'ABORT: could not load the retained device-node policy '
                        'snapshot at /work/device-node-policy/snapshot; its '
                        'recovery state remains unchanged and must be preserved '
                        'until rollback recovery is verified.',
                        proc.stderr,
                    )
                    self.assertEqual(snapshot.read_text(), retained)
                    self.assertFalse(
                        [e for e in events if e.startswith(('prepare:', 'unbind:', 'bind:'))]
                    )

    def test_verified_node_policy_rollback_removes_persistent_snapshot(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())

    def test_rollback_rechecks_drm_device_before_replaying_policy(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'dri/card0': ('0', '44', '660')},
            recreate_policy_nodes='1',
            replace_drm_after_lock='/dev/dri/card0',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('replace-drm-node:card0', events)
        self.assertIn(
            'Could not restore the device-node policy for /dev/dri/card0: '
            'the DRM device changed.',
            proc.stderr,
        )
        self.assertEqual(states['_dev_dri_card0'], '0:0:0000')
        self.assertFalse([e for e in events if e.startswith('chown:')])
        self.assertNotIn('chmod:660 /dev/dri/card0', events)
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_rechecks_drm_device_before_restoring_mode(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'dri/card0': ('0', '44', '660')},
            recreate_policy_nodes='1',
            replace_drm_before_mode='/dev/dri/card0',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('replace-drm-node:card0', events)
        self.assertIn(
            'Could not restore the device-node policy for /dev/dri/card0: '
            'the DRM device changed.',
            proc.stderr,
        )
        self.assertEqual(states['_dev_dri_card0'], '0:44:0000')
        self.assertIn('chown:0:44 /dev/dri/card0', events)
        self.assertNotIn('chmod:660 /dev/dri/card0', events)
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_restores_source_node_policy_before_alias_publication(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            aliases='1',
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
        alias_bind = next(i for i, e in enumerate(events) if e.startswith('alias-bind:'))
        restore = events.index('chown:1000:1001 /dev/nvidia-rs-rmapi-gpu0')
        self.assertLess(restore, alias_bind)
        self.assertLess(events.index('chmod:600 /dev/nvidia-rs-rmapi-gpu0'), alias_bind)
        self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_restores_node_policy_after_earlier_rollback_failure(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            aliases='1',
            fail_unbind_after_effect='0000:01:00.0',
            fail_alias_bind='1',
            persistenced_active='1',
            policy_nodes={
                'nvidia0': ('1000', '1001', '600'),
                'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
            },
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not restore the previous /dev/nvidia device aliases.',
            proc.stderr,
        )
        self.assertEqual(states['_dev_nvidia0'], '1000:1001:600')
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
        alias_bind = next(i for i, e in enumerate(events) if e.startswith('alias-bind:'))
        restore = events.index('chown:1000:1001 /dev/nvidia-rs-rmapi-gpu0')
        self.assertLess(restore, alias_bind)
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_restores_node_policy_after_unconfirmed_preparation(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            fail_prepare='1',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not confirm removal preparation for '
            '/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0.',
            proc.stderr,
        )
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_quarantines_node_policy_for_unverified_binding(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
            recreate_policy_nodes='1',
            fail_bind_with_device='0000:01:00.0',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not verify the new binding for 0000:01:00.0. It may be draining.',
            proc.stderr,
        )
        self.assertIn(
            'Could not restore the device-node policy for '
            '/dev/nvidia-rs-rmapi-gpu0: the PCI binding at 0000:01:00.0 is unverified.',
            proc.stderr,
        )
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:0000')
        self.assertFalse([e for e in events if e.startswith(('chown:', 'setfacl:'))])
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_skips_node_policy_for_changed_pci_binding(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            replace_after_bind='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:666')
        self.assertFalse([e for e in events if e.startswith(('chown:', 'chmod:', 'setfacl:'))])
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_skips_policy_replay_when_numbered_node_owner_changes_between_passes(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
            recreate_policy_nodes='1',
            swap_minor_owner_after_lock='/dev/nvidia-rs-rmapi-gpu0',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('swap-minor-owner', events)
        self.assertIn(
            'Leaving the device-node policy for /dev/nvidia-rs-rmapi-gpu0 '
            'unchanged: its GPU minor is owned by 0000:02:00.0.',
            proc.stderr,
        )
        self.assertNotEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
        self.assertFalse([e for e in events if e.startswith(('chown:', 'setfacl:'))])
        self.assertNotIn('chmod:600 /dev/nvidia-rs-rmapi-gpu0', events)

    def test_rollback_stops_before_mode_when_numbered_node_owner_changes_during_restore(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
            recreate_policy_nodes='1',
            swap_minor_owner_after_chown='/dev/nvidia-rs-rmapi-gpu0',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn('swap-minor-owner', events)
        self.assertIn('chown:1000:1001 /dev/nvidia-rs-rmapi-gpu0', events)
        self.assertIn(
            'Leaving the device-node policy for /dev/nvidia-rs-rmapi-gpu0 '
            'unchanged: its GPU minor is owned by 0000:02:00.0.',
            proc.stderr,
        )
        self.assertFalse(
            states['_dev_nvidia-rs-rmapi-gpu0'].endswith(':600'),
            states['_dev_nvidia-rs-rmapi-gpu0'],
        )
        self.assertNotIn('chmod:600 /dev/nvidia-rs-rmapi-gpu0', events)

    def test_rollback_removes_unexpected_extended_acl(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        proc, events, states, acls = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('0', '0', '640')},
            recreated_acls={'nvidia-rs-rmapi-gpu0': acl_text},
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:640')
        self.assertIn('setfacl:setfacl -b -- /dev/nvidia-rs-rmapi-gpu0', events)
        self.assertNotIn('_dev_nvidia-rs-rmapi-gpu0', acls)
        self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_fails_closed_when_unexpected_acl_cannot_be_removed(self):
        acl_text = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('0', '0', '640')},
            recreated_acls={'nvidia-rs-rmapi-gpu0': acl_text},
            recreate_policy_nodes='1',
            no_acl_tools='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not restore the device-node ACL for /dev/nvidia-rs-rmapi-gpu0: '
            'unexpected extended ACL and setfacl is unavailable.',
            proc.stderr,
        )
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:0000')
        self.assertFalse([e for e in events if e.startswith('setfacl:')])
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_fails_closed_when_acl_mask_changes_after_restore(self):
        # A concurrent mask change can leave the recorded mode's group bits and
        # the recorded ACL mask inconsistent; restoring the mode updates the
        # ACL mask, so the final ACL check must fail closed.
        saved_acl = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        proc, events, states, acls = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('0', '0', '600')},
            policy_acls={'nvidia-rs-rmapi-gpu0': saved_acl},
            recreate_policy_nodes='1',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not verify the device-node ACL for /dev/nvidia-rs-rmapi-gpu0.',
            proc.stderr,
        )
        self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:600')
        self.assertIn('mask::---', acls['_dev_nvidia-rs-rmapi-gpu0'])
        self.assertIn(
            'Leaving nvidia-persistenced stopped until the device nodes are restored.',
            proc.stderr,
        )
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_rejects_conflicting_stale_alias_and_source_policy(self):
        acl_a = (
            'user::rw-\nuser:1000:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        acl_b = (
            'user::rw-\nuser:1001:r--\ngroup::r--\n'
            'mask::r--\nother::---\n'
        )
        cases = (
            ({'nvidia0': ('1000', '1001', '600'),
              'nvidia-rs-rmapi-gpu0': ('0', '0', '666')}, None),
            ({'nvidia0': ('0', '0', '600'),
              'nvidia-rs-rmapi-gpu0': ('0', '0', '600')},
             {'nvidia0': acl_a, 'nvidia-rs-rmapi-gpu0': acl_b}),
        )
        for policy_nodes, policy_acls in cases:
            with self.subTest(policy_nodes=policy_nodes, policy_acls=policy_acls):
                proc, events = self.exercise(
                    devices=('0000:01:00.0',),
                    aliases='1',
                    policy_nodes=policy_nodes,
                    policy_acls=policy_acls,
                )
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertIn(
                    'ABORT: the saved alias /dev/nvidia0 and its source '
                    '/dev/nvidia-rs-rmapi-gpu0 have conflicting access policies.',
                    proc.stderr,
                )
                self.assertFalse(
                    [e for e in events
                     if e.startswith(('umount:', 'prepare:', 'unbind:', 'bind:'))]
                )

    def test_retry_queues_missing_alias_publication_from_retained_snapshot(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                fail_alias_bind='1',
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            self.assertIn(
                'alias|nvidia0|/dev/nvidia-rs-rmapi-gpu0|0000:01:00.0|0|',
                snapshot.read_text(),
            )
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                aliases='0',
                publish_alias_on_bind='nvidia0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            binds = [e for e in events if e.startswith('alias-bind:')]
            self.assertEqual(len(binds), 1, events)
            self.assertIn('--only nvidia0', binds[0])
            self.assertIn('--pin nvidia0=0000:01:00.0,', binds[0])
            self.assertIn('alias-publish-before:nvidia0:absent', events)
            self.assertIn('alias-publish-after:nvidia0:same', events)
            self.assertEqual(states['_dev_nvidia0'], '1000:1001:600')
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())

    def test_retry_rejects_unpublished_alias_stub_after_failed_publication(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                fail_alias_bind='1',
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                aliases='0',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            binds = [e for e in events if e.startswith('alias-bind:')]
            self.assertEqual(len(binds), 1, events)
            self.assertIn(
                'Could not verify /dev/nvidia0: the saved alias was not '
                'republished from /dev/nvidia-rs-rmapi-gpu0.',
                proc.stderr,
            )
            self.assertEqual(states['_dev_nvidia0'], '1000:1001:600')
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.assertTrue((work / 'device-node-policy' / 'snapshot').is_file())

    def test_retry_rejects_retained_native_guard_mismatch_before_publication(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                native_nodes=True,
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                fail_chmod='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            committed = snapshot.read_text()
            self.assertIn('/dev/nvidia0|1000:1001:600|', committed)
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0', '0000:02:00.0'),
                minors={'0000:01:00.0': 1, '0000:02:00.0': 0},
                legacy=('0000:01:00.0', '0000:02:00.0'),
                persistenced_active='1',
                native_nodes=True,
                policy_nodes={
                    'nvidia0': ('0', '0', '666'),
                    'nvidia-rs-rmapi-gpu0': ('0', '0', '666'),
                    'nvidia-rs-rmapi-gpu1': ('0', '0', '666'),
                },
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: the retained device-node policy for /dev/nvidia0 no '
                'longer matches the PCI device at 0000:02:00.0.',
                proc.stderr,
            )
            self.assertEqual(snapshot.read_text(), committed)
            self.assertFalse(
                [e for e in events
                 if e.startswith(('prepare:', 'unbind:', 'bind:'))]
            )

    def test_retry_rejects_retained_alias_minor_swap_before_teardown(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                fail_chmod='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            committed = snapshot.read_text()
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0', '0000:02:00.0'),
                minors={'0000:01:00.0': 1, '0000:02:00.0': 0},
                legacy=('0000:01:00.0', '0000:02:00.0'),
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: the retained device alias /dev/nvidia0 no longer '
                'matches its snapshotted PCI device.',
                proc.stderr,
            )
            self.assertEqual(snapshot.read_text(), committed)
            self.assertFalse(
                [e for e in events
                 if e.startswith(('prepare:', 'unbind:', 'bind:'))]
            )

    def test_retry_recovers_retained_alias_when_original_gpu_is_unbound(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                fail_bind='0000:01:00.0',
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            self.assertIn(
                'alias|nvidia0|/dev/nvidia-rs-rmapi-gpu0|0000:01:00.0|0|',
                snapshot.read_text(),
            )
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                aliases='0',
                publish_alias_on_bind='nvidia0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            bind_events = [
                i for i, e in enumerate(events) if e == 'bind:0000:01:00.0'
            ]
            unbind_events = [
                i for i, e in enumerate(events) if e == 'unbind:0000:01:00.0'
            ]
            self.assertTrue(bind_events, events)
            self.assertTrue(unbind_events, events)
            self.assertLess(bind_events[0], unbind_events[0], events)
            self.assertIn('Rebound device 0000:01:00.0.', proc.stderr)
            self.assertIn('alias-publish-before:nvidia0:absent', events)
            self.assertIn('alias-publish-after:nvidia0:same', events)
            self.assertEqual(states['_dev_nvidia0'], '1000:1001:600')
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())

    def test_retry_rejects_replacement_device_for_retained_unbound_alias(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                fail_bind='0000:01:00.0',
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            committed = snapshot.read_text()
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                pci_attributes={
                    '0000:01:00.0': ('0x10de', '0x1b80', '0x10de', '0x1041'),
                },
                persistenced_active='1',
                aliases='0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('0', '0', '666')},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: the retained device alias /dev/nvidia0 no longer '
                'matches its snapshotted PCI device.',
                proc.stderr,
            )
            self.assertEqual(snapshot.read_text(), committed)
            self.assertFalse(
                [e for e in events
                 if e.startswith(('prepare:', 'unbind:', 'bind:'))]
            )

    def test_retry_restricts_recovered_nodes_when_a_later_failure_exits(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                fail_bind='0000:01:00.0',
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            committed = snapshot.read_text()
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                fail_snapshot_commit='1',
                persistenced_active='1',
                aliases='0',
                policy_nodes={
                    'nvidia-rs-rmapi-gpu0': ('0', '0', '666'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('bind:0000:01:00.0', events)
            self.assertIn(
                'ABORT: could not save the device-node policy snapshot.',
                proc.stderr,
            )
            # Recovery applies the saved ownership, then the failure exit
            # restricts the mode to 0000.
            self.assertEqual(
                states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:0000')
            self.assertIn(
                'chmod:0000 /dev/nvidia-rs-rmapi-gpu0', events
            )
            self.assertEqual(snapshot.read_text(), committed)
            self.assertFalse(
                [e for e in events
                 if e.startswith(('prepare:', 'unbind:'))]
            )

    def test_retry_rejects_successor_binding_after_verified_recovery_bind(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                fail_bind='0000:01:00.0',
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            committed = snapshot.read_text()
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                persistenced_active='1',
                aliases='0',
                replace_recovered_binding_on_check='0000:01:00.0',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'replace-recovered-binding:0000:01:00.0', events
            )
            self.assertEqual(
                [e for e in events if e.startswith('bind:')],
                ['bind:0000:01:00.0'],
            )
            self.assertIn(
                'ABORT: the recovered PCI binding for 0000:01:00.0 changed '
                'before it could be recorded.',
                proc.stderr,
            )
            self.assertEqual(snapshot.read_text(), committed)
            self.assertFalse(
                [e for e in events
                 if e.startswith(('prepare:', 'unbind:'))]
            )

    def test_retry_recovers_retained_unbound_aliases_in_minor_order(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                'alias|nvidia0|/dev/nvidia-rs-rmapi-gpu0|0000:01:00.0|0|'
                f'{identity}\n'
                'alias|nvidia1|/dev/nvidia-rs-rmapi-gpu1|0000:02:00.0|1|'
                f'{identity}\n'
                f'/dev/nvidia0|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||0000:01:00.0|{identity}\n'
                f'/dev/nvidia-rs-rmapi-gpu0|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||0000:01:00.0|{identity}\n'
                f'/dev/nvidia1|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:02:00.0||0000:02:00.0|{identity}\n'
                f'/dev/nvidia-rs-rmapi-gpu1|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:02:00.0||0000:02:00.0|{identity}\n'
            )
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0', '0000:02:00.0'),
                minors={'0000:01:00.0': 0, '0000:02:00.0': 1},
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                aliases='0',
                publish_alias_on_bind='nvidia0 nvidia1',
                policy_nodes={
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000'),
                    'nvidia-rs-rmapi-gpu1': ('1000', '1001', '0000'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            bind0 = [i for i, e in enumerate(events)
                     if e == 'bind:0000:01:00.0']
            bind1 = [i for i, e in enumerate(events)
                     if e == 'bind:0000:02:00.0']
            self.assertTrue(bind0, events)
            self.assertTrue(bind1, events)
            self.assertLess(bind0[0], bind1[0], events)
            self.assertEqual(len(bind1), 1, events)
            self.assertLess(bind1[0], bind0[1], events)
            self.assertNotIn('not the next free minor', proc.stderr)
            self.assertNotIn('could not be recovered', proc.stderr)
            self.assertEqual(states['_dev_nvidia0'], '1000:1001:600')
            self.assertEqual(states['_dev_nvidia1'], '1000:1001:600')
            self.assertEqual(
                states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertEqual(
                states['_dev_nvidia-rs-rmapi-gpu1'], '1000:1001:600')
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())

    def test_retry_rejects_retained_drm_guard_mismatch_before_publication(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                policy_nodes={'dri/card0': ('0', '44', '660')},
                recreate_policy_nodes='1',
                fail_chmod='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            committed = snapshot.read_text()
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:02:00.0',),
                legacy=('0000:02:00.0',),
                persistenced_active='1',
                policy_nodes={'dri/card0': ('0', '44', '660')},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: the retained device-node policy for /dev/dri/card0 no '
                'longer matches the PCI device at 0000:02:00.0.',
                proc.stderr,
            )
            self.assertEqual(snapshot.read_text(), committed)
            self.assertFalse(
                [e for e in events
                 if e.startswith(('prepare:', 'unbind:', 'bind:'))]
            )

    def test_retry_rejects_unguarded_retained_policy_gaining_a_guard(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            retained = (
                'version|1\n'
                '/dev/nvidia-rs-0000:01:00.0|0:0:666|none|-||||\n'
            )
            snapshot.write_text(retained)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                persistenced_active='1',
                policy_nodes={'nvidia-rs-0000:01:00.0': ('0', '0', '666')},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: the retained device-node policy for '
                '/dev/nvidia-rs-0000:01:00.0 no longer matches the PCI '
                'device at 0000:01:00.0.',
                proc.stderr,
            )
            self.assertEqual(snapshot.read_text(), retained)
            self.assertFalse(
                [e for e in events
                 if e.startswith(('prepare:', 'unbind:', 'bind:'))]
            )

    def test_retry_recovers_lower_retained_minor_when_a_higher_minor_is_bound(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                'alias|nvidia0|/dev/nvidia-rs-rmapi-gpu0|0000:01:00.0|0|'
                f'{identity}\n'
                'alias|nvidia1|/dev/nvidia-rs-rmapi-gpu1|0000:02:00.0|1|'
                f'{identity}\n'
                f'binding|0000:01:00.0|0|{identity}\n'
                f'binding|0000:02:00.0|1|{identity}\n'
            )
            proc, events, states, _ = self.exercise(
                devices=('0000:02:00.0',),
                unbound_devices=('0000:01:00.0',),
                minors={'0000:02:00.0': 1},
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                aliases='0',
                publish_alias_on_bind='nvidia0 nvidia1',
                policy_nodes={
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu1': ('1000', '1001', '600'),
                },
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertNotIn('GPU minor 0 is vacant', proc.stderr)
            self.assertIn('bind:0000:01:00.0', events)
            self.assertIn('Rebound device 0000:01:00.0.', proc.stderr)
            alias_binds = [e for e in events if e.startswith('alias-bind:')]
            self.assertEqual(len(alias_binds), 1, events)
            self.assertIn('--only nvidia0 nvidia1', alias_binds[0])
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu1'], '1000:1001:600')
            self.assertIn('systemctl:start nvidia-persistenced', events)

    def test_retry_recovers_retained_binding_without_a_mounted_numbered_alias(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                f'/dev/nvidia-rs-rmapi-gpu0|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||0000:01:00.0|{identity}\n'
                f'binding|0000:01:00.0|0|{identity}\n'
            )
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                aliases='0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('bind:0000:01:00.0', events)
            self.assertIn('Rebound device 0000:01:00.0.', proc.stderr)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())

        # A failed bind that was still issued queues a udev add event. It must
        # be settled before the EXIT trap restricts the recreated nodes, so a
        # later add event cannot widen a node the trap locked down.
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            snapshot.write_text(
                'version|1\n'
                f'/dev/nvidia-rs-rmapi-gpu0|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||0000:01:00.0|{identity}\n'
                f'binding|0000:01:00.0|0|{identity}\n'
            )
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                persistenced_active='1',
                aliases='0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                recreate_policy_nodes='1',
                fail_bind_with_device='0000:01:00.0',
                late_udev_after_exit='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('bind:0000:01:00.0', events)
            settle = 'udevadm:settle --timeout=30'
            self.assertIn(settle, events)
            self.assertLess(events.index('bind:0000:01:00.0'), events.index(settle))
            self.assertNotIn('udevadm:late-add', events)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:0000')

    def test_retry_restarts_persistenced_owed_by_retained_obligation(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                fail_bind='0000:01:00.0',
                persistenced_active='1',
                aliases='1',
                policy_nodes={
                    'nvidia0': ('1000', '1001', '600'),
                    'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
                },
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            snapshot = work / 'device-node-policy' / 'snapshot'
            self.assertNotIn('persistenced|restart', snapshot.read_text())
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='0',
                aliases='0',
                publish_alias_on_bind='nvidia0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '0000')},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())
            self.assertFalse((work / 'persistenced-restart').exists())

    def test_rollback_keeps_persistenced_obligation_when_restart_fails(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                fail_persistenced_start='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'Could not restart nvidia-persistenced after restoring the device nodes.',
                proc.stderr,
            )
            self.assertIn('systemctl:start nvidia-persistenced', events)
            # The node policy rollback is verified and cleaned, while the failed
            # service start keeps its restart obligation for the next run.
            self.assertFalse((work / 'device-node-policy').exists())
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                legacy=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'persistenced-restart').exists())

    def test_interrupted_install_after_module_unload_keeps_persistenced_obligation(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='1',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                extra_env={
                    'CONFIGURE_MODPROBE': '0',
                    'CONFIGURE_UDEV': '0',
                    'BIND_DEV_NODES': '0',
                    'UNLOAD_STOCK': '1',
                    'MODPROBE_FAIL': '1',
                },
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('rmmod:nvidia_rs', events)
            self.assertTrue(
                any(e.startswith('modprobe:nvidia_rs') for e in events), events
            )
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            # Unloading the old module retires the layout snapshot; the restart
            # obligation survives the failed replacement-module load.
            self.assertFalse((work / 'device-node-policy').exists())
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='0',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'persistenced-restart').exists())

    def test_successful_install_clears_persistenced_obligation(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            settings = {
                'CONFIGURE_MODPROBE': '0',
                'CONFIGURE_UDEV': '0',
                'BIND_DEV_NODES': '0',
                'UNLOAD_STOCK': '1',
            }
            proc, events, _, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='1',
                extra_env={**settings, 'MODPROBE_FAIL': '1'},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.reset_work_except_snapshot(work)
            module_dir = work / 'sys/module/nvidia_rs'
            module_dir.mkdir(parents=True)
            (module_dir / 'srcversion').write_text('fixture\n')
            proc, events, _, _ = self.exercise(
                devices=(),
                persistenced_active='0',
                extra_env=settings,
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertIn('nvdriver installed and verified.', proc.stdout)
            self.assertFalse((work / 'persistenced-restart').exists())

    def test_final_install_without_restart_obligation_reports_success(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            settings = {
                'CONFIGURE_MODPROBE': '0',
                'CONFIGURE_UDEV': '0',
                'BIND_DEV_NODES': '0',
            }
            module_dir = work / 'sys/module/nvidia_rs'
            module_dir.mkdir(parents=True)
            (module_dir / 'srcversion').write_text('fixture\n')
            proc, events, _, _ = self.exercise(
                devices=(),
                persistenced_active='0',
                extra_env=settings,
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.assertNotIn('ERROR:', proc.stderr)
            self.assertIn('nvdriver installed and verified.', proc.stdout)

    def test_coexistence_does_not_record_restart_for_daemon_it_leaves_running(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            settings = {
                'CONFIGURE_MODPROBE': '0',
                'CONFIGURE_UDEV': '0',
                'BIND_DEV_NODES': '0',
                'UNLOAD_STOCK': '0',
            }
            proc, events, _, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='1',
                extra_env={**settings, 'MODPROBE_FAIL': '1'},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'persistenced-restart').exists())
            self.reset_work_except_snapshot(work)
            module_dir = work / 'sys/module/nvidia_rs'
            module_dir.mkdir(parents=True)
            (module_dir / 'srcversion').write_text('fixture\n')
            proc, events, _, _ = self.exercise(
                devices=(),
                persistenced_active='0',
                extra_env=settings,
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'persistenced-restart').exists())

    def test_coexistence_udev_policy_rolls_back_on_early_failure(self):
        settings = {
            'CONFIGURE_MODPROBE': '0',
            'CONFIGURE_UDEV': '1',
            'PUBLISH_CHAR_ALIASES': '0',
            'BIND_DEV_NODES': '0',
            'UNLOAD_STOCK': '0',
        }
        failures = (
            ('alias discovery', {'fail_alias_list': '1'}),
            ('snapshot validation', {'rebind_during_snapshot': '1'}),
            ('prepared device', {'fail_prepare': '1'}),
        )
        for label, failure in failures:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as td:
                work = Path(td)
                proc, events = self.exercise(
                    devices=('0000:01:00.0',),
                    extra_env=settings,
                    udev_rules_prior='prior policy\n',
                    work_dir=work,
                    **failure,
                )
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                rules_dir = work / 'etc/udev/rules.d'
                self.assertEqual(
                    (rules_dir / '70-nvdriver.rules').read_text(),
                    'prior policy\n',
                )
                self.assertEqual(
                    list(rules_dir.glob('.nvdriver-policy.*')), []
                )
                self.assertNotIn('policy rollback incomplete', proc.stderr)
                self.assertGreaterEqual(
                    events.count('udevadm:control --reload-rules'), 2
                )

    def test_coexistence_udev_reload_failure_retains_recoverable_backup(self):
        settings = {
            'CONFIGURE_MODPROBE': '0',
            'CONFIGURE_UDEV': '1',
            'PUBLISH_CHAR_ALIASES': '0',
            'BIND_DEV_NODES': '0',
            'UNLOAD_STOCK': '0',
        }
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events = self.exercise(
                devices=('0000:01:00.0',),
                extra_env=settings,
                udev_rules_prior='prior policy\n',
                fail_udev_reload='1',
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            rules_dir = work / 'etc/udev/rules.d'
            self.assertEqual(
                (rules_dir / '70-nvdriver.rules').read_text(),
                'prior policy\n',
            )
            backups = list(rules_dir.glob('.nvdriver-policy.*'))
            self.assertEqual(len(backups), 1, proc.stderr)
            self.assertEqual((backups[0] / 'prior').read_text(), 'prior policy\n')
            self.assertTrue((backups[0] / 'next').is_file())
            self.assertIn('restored policy reload failed', proc.stderr)
            self.assertIn('verify daemon adoption', proc.stderr)
            self.assertIn('retained', proc.stderr)
            self.assertGreaterEqual(
                events.count('udevadm:control --reload-rules'), 2
            )

    def test_late_udev_rollback_reload_failure_retains_backup(self):
        settings = {
            'CONFIGURE_MODPROBE': '0',
            'CONFIGURE_UDEV': '1',
            'PUBLISH_CHAR_ALIASES': '0',
            'BIND_DEV_NODES': '0',
            'UNLOAD_STOCK': '0',
        }
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events = self.exercise(
                devices=('0000:01:00.0',),
                extra_env=settings,
                udev_rules_prior='prior policy\n',
                fail_alias_list='1',
                fail_udev_reload_after_first='1',
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            rules_dir = work / 'etc/udev/rules.d'
            self.assertEqual(
                (rules_dir / '70-nvdriver.rules').read_text(),
                'prior policy\n',
            )
            backups = list(rules_dir.glob('.nvdriver-policy.*'))
            self.assertEqual(len(backups), 1, proc.stderr)
            self.assertEqual((backups[0] / 'prior').read_text(), 'prior policy\n')
            self.assertTrue((backups[0] / 'next').is_file())
            self.assertEqual(
                events.count('udevadm:control --reload-rules'), 2
            )
            self.assertIn('restored policy reload failed', proc.stderr)
            self.assertIn('verify daemon adoption', proc.stderr)
            self.assertIn('retained', proc.stderr)

    def test_coexistence_udev_rollback_precedes_node_recovery_and_persistenced_handoff(self):
        settings = {
            'CONFIGURE_MODPROBE': '0',
            'CONFIGURE_UDEV': '1',
            'PUBLISH_CHAR_ALIASES': '0',
            'BIND_DEV_NODES': '0',
            'UNLOAD_STOCK': '0',
        }
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            (work / 'persistenced-restart').mkdir()
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='0',
                fail_unbind_after_effect='0000:01:00.0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                extra_env=settings,
                udev_rules_prior='prior policy\n',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            rules_dir = work / 'etc/udev/rules.d'
            self.assertEqual(
                (rules_dir / '70-nvdriver.rules').read_text(),
                'prior policy\n',
            )
            self.assertEqual(list(rules_dir.glob('.nvdriver-policy.*')), [])
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertIn('bind:0000:01:00.0', events)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'persistenced-restart').exists())
            self.assertFalse((work / 'device-node-policy').exists())
            reloads = [
                i for i, event in enumerate(events)
                if event == 'udevadm:control --reload-rules'
            ]
            self.assertGreaterEqual(len(reloads), 2)
            prior_rollback_reload = reloads[1]
            self.assertLess(
                prior_rollback_reload,
                events.index('bind:0000:01:00.0'),
            )
            self.assertLess(
                prior_rollback_reload,
                events.index('systemctl:start nvidia-persistenced'),
            )
            chown_events = [
                i for i, event in enumerate(events) if event.startswith('chown:')
            ]
            self.assertTrue(chown_events, events)
            self.assertTrue(all(prior_rollback_reload < i for i in chown_events))

    def test_coexistence_udev_rollback_failure_preserves_snapshot_and_persistenced_obligation(self):
        settings = {
            'CONFIGURE_MODPROBE': '0',
            'CONFIGURE_UDEV': '1',
            'PUBLISH_CHAR_ALIASES': '0',
            'BIND_DEV_NODES': '0',
            'UNLOAD_STOCK': '0',
        }
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            (work / 'persistenced-restart').mkdir()
            proc, events, _, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='0',
                fail_unbind_after_effect='0000:01:00.0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                extra_env=settings,
                udev_rules_prior='prior policy\n',
                fail_udev_reload_after_first='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            rules_dir = work / 'etc/udev/rules.d'
            self.assertEqual(
                (rules_dir / '70-nvdriver.rules').read_text(),
                'prior policy\n',
            )
            backups = list(rules_dir.glob('.nvdriver-policy.*'))
            self.assertEqual(len(backups), 1, proc.stderr)
            self.assertEqual((backups[0] / 'prior').read_text(), 'prior policy\n')
            self.assertIn('restored policy reload failed', proc.stderr)
            self.assertIn('preserving device-node recovery state', proc.stderr)
            self.assertNotIn('bind:0000:01:00.0', events)
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.assertTrue((work / 'device-node-policy').is_dir())
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.assertEqual(
                events.count('udevadm:control --reload-rules'), 2
            )

    def test_udev_rollback_failure_restricts_recovered_gpu_nodes(self):
        settings = {
            'CONFIGURE_MODPROBE': '0',
            'CONFIGURE_UDEV': '1',
            'PUBLISH_CHAR_ALIASES': '0',
            'BIND_DEV_NODES': '0',
            'UNLOAD_STOCK': '0',
        }
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            committed = (
                'version|1\n'
                f'/dev/nvidia-rs-rmapi-gpu0|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||0000:01:00.0|{identity}\n'
                f'binding|0000:01:00.0|0|{identity}\n'
            )
            snapshot.write_text(committed)
            (work / 'persistenced-restart').mkdir()
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                persistenced_active='0',
                aliases='0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('0', '0', '666')},
                recreate_policy_nodes='1',
                fail_bind_with_device='0000:01:00.0',
                extra_env=settings,
                udev_rules_prior='prior policy\n',
                fail_udev_reload_after_first='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('bind:0000:01:00.0', events)
            self.assertIn(
                'ABORT: restored policy reload failed; retained ',
                proc.stderr,
            )
            self.assertIn('WARN: policy rollback incomplete', proc.stderr)
            self.assertIn(
                'preserving device-node recovery state and nvidia-persistenced '
                'restart obligation for a retry',
                proc.stderr,
            )
            # The failed policy rollback leaves the widening udev ruleset in
            # memory, so the node recreated by the recovery bind is locked
            # down rather than left at its creation mode.
            self.assertIn('chmod:0000 /dev/nvidia-rs-rmapi-gpu0', events)
            self.assertEqual(
                states['_dev_nvidia-rs-rmapi-gpu0'], '0:0:0000'
            )
            # Diagnostics and retry state survive the failed policy rollback.
            self.assertEqual(snapshot.read_text(), committed)
            rules_dir = work / 'etc/udev/rules.d'
            self.assertEqual(
                (rules_dir / '70-nvdriver.rules').read_text(),
                'prior policy\n',
            )
            backups = list(rules_dir.glob('.nvdriver-policy.*'))
            self.assertEqual(len(backups), 1, proc.stderr)
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_every_teardown_exit_handler_rolls_back_pending_udev_policy(self):
        source = (ROOT / 'install.sh').read_text()
        start = source.index(
            'nvdriver_configure_udev 0 /etc/udev/rules.d/70-nvdriver.rules retain'
        )
        end = source.index('nvdriver_finish_udev commit', start)
        trap_lines = [
            line.strip()
            for line in source[start:end].splitlines()
            if 'trap ' in line and ' EXIT' in line
            and 'restrict_recovered_node_policies' in line
        ]
        self.assertEqual(len(trap_lines), 4)
        rollback_traps = [
            line for line in trap_lines
            if 'rollback_pending_udev_policy' in line
        ]
        self.assertEqual(len(rollback_traps), 3)
        helper = source[
            source.index('rollback_pending_udev_policy() {'):
            source.index('# In coexistence mode, require permission-only rules')
        ]
        self.assertIn('nvdriver_finish_udev rollback', helper)
        self.assertIn('return 1', helper)
        for line in rollback_traps:
            self.assertIn('if rollback_pending_udev_policy; then', line)
            self.assertLess(
                line.index('if rollback_pending_udev_policy; then'),
                line.index('restrict_recovered_node_policies'),
            )
            # A failed udev policy rollback skips the normal recovery step,
            # so its EXIT trap still restricts recreated GPU nodes fail-closed
            # while leaving the recovery snapshot for a retry.
            self.assertIn('else restrict_recovered_node_policies || true; fi', line)
            self.assertLess(
                line.index('clear_rollback_images'),
                line.index('else restrict_recovered_node_policies'),
            )
        for line in trap_lines:
            self.assertIn('release_policy_lock', line)

    def test_final_install_start_failure_keeps_persistenced_obligation(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            settings = {
                'CONFIGURE_MODPROBE': '0',
                'CONFIGURE_UDEV': '0',
                'BIND_DEV_NODES': '0',
            }
            (work / 'persistenced-restart').mkdir()
            module_dir = work / 'sys/module/nvidia_rs'
            module_dir.mkdir(parents=True)
            (module_dir / 'srcversion').write_text('fixture\n')
            proc, events, _, _ = self.exercise(
                devices=(),
                persistenced_active='0',
                extra_env={**settings, 'FAIL_PERSISTENCED_START': '1'},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertIn(
                'ERROR: nvdriver installation verified, but nvidia-persistenced did not restart',
                proc.stderr,
            )
            self.assertIn(
                'The saved restart obligation at '
                '/work/persistenced-restart is preserved for another run.',
                proc.stderr,
            )
            self.assertNotIn('nvdriver installed and verified.', proc.stdout)
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.reset_work_except_snapshot(work)
            module_dir = work / 'sys/module/nvidia_rs'
            module_dir.mkdir(parents=True)
            (module_dir / 'srcversion').write_text('fixture\n')
            proc, events, _, _ = self.exercise(
                devices=(),
                persistenced_active='0',
                extra_env=settings,
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertIn('nvdriver installed and verified.', proc.stdout)
            self.assertFalse((work / 'persistenced-restart').exists())

    def test_prepare_failure_says_reboot_when_the_driver_reported_it(self):
        proc, events = self.exercise(fail_prepare='1', reboot_bdf='0000:01:00.0')
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not confirm removal preparation for '
            '/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0. '
            'The driver reports that a reboot is required before binding this GPU '
            'again or unloading the module.',
            proc.stderr,
        )
        self.assertNotIn('retry installation', proc.stderr)
        self.assertNotIn('bind:0000:01:00.0', events)

    def test_prepare_failure_says_retry_when_no_reboot_was_reported(self):
        proc, events = self.exercise(fail_prepare='1', reboot_bdf='0000:09:00.0')
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not confirm removal preparation for '
            '/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0. '
            'It may be draining; retry installation.',
            proc.stderr,
        )
        self.assertNotIn('reboot is required', proc.stderr)
        # master stops the calibrator before unloading (nvdriver-tune.service)
        self.assertEqual(events, ['systemctl:stop nvdriver-tune.service', 'prepare:0000:01:00.0'])

    def test_prepare_failure_reports_unknown_when_logs_are_unreadable(self):
        proc, events = self.exercise(
            fail_prepare='1', logs_unreadable='1', persistenced_active='1',
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Could not confirm removal preparation for '
            '/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0: the kernel log is '
            "unreadable, so the driver's retirement state is unknown.",
            proc.stderr,
        )
        self.assertIn('reboot before binding this GPU again', proc.stderr)
        self.assertIn('retry installation', proc.stderr)
        self.assertIn(
            'Keep nvidia-persistenced stopped while removal preparation is unknown',
            proc.stderr,
        )
        self.assertNotIn('It may be draining; retry installation.', proc.stderr)
        self.assertNotIn('bind:0000:01:00.0', events)
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_settles_udev_after_an_unverified_rebind(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
            recreate_policy_nodes='1',
            fail_bind_with_device='0000:01:00.0',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        settle = 'udevadm:settle --timeout=30'
        self.assertIn(settle, events)
        self.assertLess(events.index('bind:0000:01:00.0'), events.index(settle))
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_rollback_settles_udev_when_post_bind_minor_verification_fails(self):
        proc, events, states, _ = self.exercise(
            devices=('0000:01:00.0',),
            legacy=('0000:01:00.0',),
            fail_unbind_after_effect='0000:01:00.0',
            persistenced_active='1',
            aliases='1',
            policy_nodes={
                'nvidia0': ('1000', '1001', '600'),
                'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600'),
            },
            recreate_policy_nodes='1',
            wrong_minor_after_bind='0000:01:00.0',
            return_policy=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'PCI bind assigned GPU minor 9 to 0000:01:00.0, expected 0.',
            proc.stderr,
        )
        settle = 'udevadm:settle --timeout=30'
        self.assertIn(settle, events)
        self.assertLess(events.index('bind:0000:01:00.0'), events.index(settle))
        self.assertIn(
            'Could not restore /dev/nvidia0: 0000:01:00.0 no longer has its original GPU minor.',
            proc.stderr,
        )
        self.assertFalse([e for e in events if e.startswith('alias-bind:')])
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_reboot_required_tells_how_to_restart_persistenced_after_the_reboot(self):
        proc, events = self.exercise(fail_prepare='1', reboot_bdf='0000:01:00.0',
                                     persistenced_active='1')
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "Leave nvidia-persistenced stopped until the reboot; afterwards run "
            "'sudo systemctl start nvidia-persistenced' if it is not active.",
            proc.stderr,
        )
        self.assertNotIn('successful retry', proc.stderr)
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_retry_keeps_persistenced_stopped_until_a_successful_retry(self):
        proc, events = self.exercise(fail_prepare='1', reboot_bdf='0000:09:00.0',
                                     persistenced_active='1')
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'Start nvidia-persistenced and verify it is active after a successful retry.',
            proc.stderr,
        )
        self.assertNotIn('until the reboot', proc.stderr)
        self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_failed_rollback_retains_expected_vf_count_and_withholds_persistenced(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='1',
                aliases='0',
                vf_counts={'0000:01:00.0': 0},
                enable_vfs_on_unbind='0000:01:00.0',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'Incomplete rollback for 0000:01:00.0: expected 0 enabled VFs.',
                proc.stderr,
            )
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            snapshot = work / 'device-node-policy' / 'snapshot'
            self.assertIn('vf|0000:01:00.0|0', snapshot.read_text())

    def test_retry_refuses_reduced_vf_count_from_retained_snapshot(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                f'binding|0000:01:00.0|0|{identity}\n'
                'vf|0000:01:00.0|2\n'
            )
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='0',
                aliases='0',
                vf_counts={'0000:01:00.0': 0},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: the enabled VF count for 0000:01:00.0 changed since the '
                'rollback snapshot: expected 2, found 0. The installer refuses '
                'PF teardown while SR-IOV VFs are enabled because nvidia_rs may '
                'disable them on unbind and the installer does not recreate them. '
                'Disable all VFs and rerun with RECONCILE_VF_COUNTS=1 to release '
                'the recorded count.',
                proc.stderr,
            )
            self.assertNotIn('prepare:0000:01:00.0', events)
            self.assertFalse([e for e in events if e.startswith('unbind:')])
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.assertIn('vf|0000:01:00.0|2', snapshot.read_text())

    def test_retry_refuses_reduced_vf_count_after_recovering_retained_binding(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                f'binding|0000:01:00.0|0|{identity}\n'
                'vf|0000:01:00.0|2\n'
            )
            proc, events, states, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                aliases='0',
                vf_counts={'0000:01:00.0': 0},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('bind:0000:01:00.0', events)
            self.assertIn(
                'ABORT: the enabled VF count for 0000:01:00.0 changed since the '
                'rollback snapshot: expected 2, found 0. The installer refuses '
                'PF teardown while SR-IOV VFs are enabled because nvidia_rs may '
                'disable them on unbind and the installer does not recreate them. '
                'Disable all VFs and rerun with RECONCILE_VF_COUNTS=1 to release '
                'the recorded count.',
                proc.stderr,
            )
            self.assertNotIn('prepare:0000:01:00.0', events)
            self.assertFalse([e for e in events if e.startswith('unbind:')])
            self.assertIn('vf|0000:01:00.0|2', snapshot.read_text())

    def test_refuses_teardown_of_enabled_vfs_regardless_of_driver_binding(self):
        for driver_bound in (False, True):
            with self.subTest(driver_bound=driver_bound), \
                 tempfile.TemporaryDirectory() as td:
                work = Path(td)
                proc, events = self.exercise(
                    devices=('0000:01:00.0',),
                    persistenced_active='1',
                    vf_counts={'0000:01:00.0': 2},
                    vf_driver_bound=('0000:01:00.0',) if driver_bound else (),
                    work_dir=work,
                )
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertIn(
                    'ABORT: 0000:01:00.0 has 2 enabled SR-IOV VFs. The installer '
                    'cannot verify that the kernel counts them as guest-assigned, '
                    'so nvidia_rs may disable them on unbind and they are not '
                    'recreated. Disable them with \'echo 0 | sudo tee '
                    '/sys/bus/pci/devices/0000:01:00.0/sriov_numvfs\' and rerun.',
                    proc.stderr,
                )
                self.assertFalse(
                    [e for e in events if e.startswith(('prepare:', 'unbind:'))]
                )
                self.assertFalse((work / 'persistenced-stopped').exists())
                self.assertNotIn('systemctl:start nvidia-persistenced', events)

    def test_live_vf_count_reenabled_after_prepare_refuses_unbind(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0',),
            persistenced_active='0',
            aliases='0',
            vf_counts={'0000:01:00.0': 0},
            extra_env={'ENABLE_VFS_BEFORE_UNBIND': '0000:01:00.0'},
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: 0000:01:00.0 has 2 enabled SR-IOV VFs before unbind. '
            'The installer cannot verify that the kernel counts them as '
            'guest-assigned, so nvidia_rs may disable them on unbind and '
            'they are not recreated. Disable them with \'echo 0 | sudo tee '
            '/sys/bus/pci/devices/0000:01:00.0/sriov_numvfs\' and rerun.',
            proc.stderr,
        )
        self.assertIn('prepare:0000:01:00.0', events)
        self.assertNotIn('unbind:0000:01:00.0', events)

    def test_unreadable_live_vf_count_refuses_unbind(self):
        proc, events = self.exercise(
            devices=('0000:01:00.0',),
            persistenced_active='0',
            aliases='0',
            vf_counts={'0000:01:00.0': 0},
            extra_env={'BREAK_VF_COUNT_BEFORE_UNBIND': '0000:01:00.0'},
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            'ABORT: the enabled VF count for 0000:01:00.0 could not be read '
            'before unbind. Verify its SR-IOV configuration and rerun.',
            proc.stderr,
        )
        self.assertIn('prepare:0000:01:00.0', events)
        self.assertNotIn('unbind:0000:01:00.0', events)

    def test_retained_vf_count_refusal_names_reconcile(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                f'binding|0000:01:00.0|0|{identity}\n'
                'vf|0000:01:00.0|2\n'
            )
            proc, events, _, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='0',
                aliases='0',
                vf_counts={'0000:01:00.0': 2},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: 0000:01:00.0 has 2 enabled SR-IOV VFs. The installer '
                'cannot verify that the kernel counts them as guest-assigned, '
                'so nvidia_rs may disable them on unbind and they are not '
                'recreated. Disable them with \'echo 0 | sudo tee '
                '/sys/bus/pci/devices/0000:01:00.0/sriov_numvfs\' and rerun. '
                'Set RECONCILE_VF_COUNTS=1 on the rerun to release the retained '
                'VF count.',
                proc.stderr,
            )
            self.assertNotIn('prepare:0000:01:00.0', events)
            self.assertFalse([e for e in events if e.startswith('unbind:')])

    def test_reconciles_retained_vf_count_when_operator_disabled_vfs(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                f'/dev/nvidia-rs-rmapi-gpu0|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||'
                f'0000:01:00.0|{identity}\n'
                f'binding|0000:01:00.0|0|{identity}\n'
                'vf|0000:01:00.0|2\n'
            )
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='0',
                aliases='0',
                vf_counts={'0000:01:00.0': 0},
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                extra_env={'RECONCILE_VF_COUNTS': '1'},
                fail_prepare='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'note: reconciling the retained VF count for 0000:01:00.0 '
                'from 2 to 0 (all VFs disabled).',
                proc.stderr,
            )
            self.assertIn('prepare:0000:01:00.0', events)
            self.assertIn('vf|0000:01:00.0|0', snapshot.read_text())

    def test_retry_recovers_retained_binding_and_reconciles_disabled_vfs(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                f'binding|0000:01:00.0|0|{identity}\n'
                'vf|0000:01:00.0|2\n'
            )
            proc, events, _, _ = self.exercise(
                devices=(),
                unbound_devices=('0000:01:00.0',),
                aliases='0',
                vf_counts={'0000:01:00.0': 0},
                extra_env={
                    'RECONCILE_VF_COUNTS': '1',
                    'CONFIGURE_MODPROBE': '0',
                    'CONFIGURE_UDEV': '0',
                    'BIND_DEV_NODES': '0',
                    'MODPROBE_FAIL': '1',
                },
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn('bind:0000:01:00.0', events)
            self.assertIn(
                'note: reconciling the retained VF count for 0000:01:00.0 '
                'from 2 to 0 (all VFs disabled).',
                proc.stderr,
            )
            self.assertIn('rmmod:nvidia_rs', events)

    def test_restart_obligation_recorded_before_legacy_snapshot_rewrite(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                f'/dev/nvidia-rs-rmapi-gpu0|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||'
                f'0000:01:00.0|{identity}\n'
                f'binding|0000:01:00.0|0|{identity}\n'
                'persistenced|restart\n'
            )
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='0',
                aliases='0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                extra_env={'FAIL_PERSISTENCED_OBLIGATION': '1'},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: could not record the nvidia-persistenced restart '
                'obligation at /work/persistenced-restart.',
                proc.stderr,
            )
            self.assertIn('persistenced|restart', snapshot.read_text())
            self.assertFalse(
                [e for e in events if e.startswith(('prepare:', 'unbind:'))]
            )
            self.reset_work_except_snapshot(work)
            proc, events, states, _ = self.exercise(
                devices=('0000:01:00.0',),
                fail_unbind_after_effect='0000:01:00.0',
                persistenced_active='0',
                aliases='0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                recreate_policy_nodes='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertEqual(states['_dev_nvidia-rs-rmapi-gpu0'], '1000:1001:600')
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())
            self.assertFalse((work / 'persistenced-restart').exists())

    def test_restart_obligation_recorded_before_snapshot_commit(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            snapshot = snapshot_dir / 'snapshot'
            identity = '0x10de:0x1b06:0x10de:0x1040'
            snapshot.write_text(
                'version|1\n'
                f'/dev/nvidia-rs-rmapi-gpu0|1000:1001:600|none|-|'
                f'/sys/bus/pci/drivers/nvidia_rs/0000:01:00.0||'
                f'0000:01:00.0|{identity}\n'
                f'binding|0000:01:00.0|0|{identity}\n'
                'persistenced|restart\n'
            )
            proc, events, _, _ = self.exercise(
                devices=('0000:01:00.0',),
                persistenced_active='0',
                aliases='0',
                policy_nodes={'nvidia-rs-rmapi-gpu0': ('1000', '1001', '600')},
                fail_snapshot_commit='1',
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn(
                'ABORT: could not save the device-node policy snapshot.',
                proc.stderr,
            )
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.assertIn('persistenced|restart', snapshot.read_text())
            self.assertFalse(
                [e for e in events if e.startswith(('prepare:', 'unbind:'))]
            )

    def test_legacy_obligation_recorded_when_snapshot_write_is_skipped(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            snapshot_dir = work / 'device-node-policy'
            snapshot_dir.mkdir()
            (snapshot_dir / 'snapshot').write_text(
                'version|1\npersistenced|restart\n'
            )
            settings = {
                'CONFIGURE_MODPROBE': '0',
                'CONFIGURE_UDEV': '0',
                'BIND_DEV_NODES': '0',
            }
            proc, events, _, _ = self.exercise(
                devices=(),
                persistenced_active='0',
                extra_env={**settings, 'MODPROBE_FAIL': '1'},
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertTrue((work / 'persistenced-restart').is_dir())
            self.assertNotIn('systemctl:start nvidia-persistenced', events)
            self.reset_work_except_snapshot(work)
            module_dir = work / 'sys/module/nvidia_rs'
            module_dir.mkdir(parents=True)
            (module_dir / 'srcversion').write_text('fixture\n')
            proc, events, _, _ = self.exercise(
                devices=(),
                persistenced_active='0',
                extra_env=settings,
                return_policy=True,
                work_dir=work,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn('systemctl:start nvidia-persistenced', events)
            self.assertFalse((work / 'device-node-policy').exists())
            self.assertFalse((work / 'persistenced-restart').exists())


if __name__ == '__main__':
    unittest.main()
