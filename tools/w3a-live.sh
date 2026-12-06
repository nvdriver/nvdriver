#!/bin/sh
# W3A: the five-command VOLT sequence as a no-op at the boot rail.
# GPU1 only, stock GPU0, route stopped. Uses the live late CLK 0x0b vector
# (1.237 GHz domains) and the live 8 x 0x18 SET/SAN payload.
set -u
export RTK_DISABLED=1
BDF=0000:03:00.0
QA=/home/master/.cache/driver-qa
STAMP=$(date +%Y%m%d-%H%M%S)
LOG=$QA/w3a-$STAMP.log
TARGET_UV=${TARGET_UV:-718750}
exec >>"$LOG" 2>&1
mark() { echo "$(date +%H:%M:%S) $*"; sync; }

cd /home/master/nvdriver-voyager || exit 1
mark "W3A start boot=$(uptime -s) target=$TARGET_UV module=$(sha256sum kernel-open/nvidia_rs.ko | cut -d' ' -f1)"
/home/master/sm70-guard.sh >/dev/null 2>&1 && mark "guard PASS" || mark "guard FAIL"
# The kernel ring still contains the historical W2 halt note (2026-12-04
# 17106). The stock driver was rebound after the bus reset and both GPUs are
# healthy; save the history, clear the ring, and let the post-window check
# catch a *new* dead0007 from this attempt.
dmesg -T > "$QA/w3a-prewindow-$STAMP.log" 2>/dev/null
dmesg -C >/dev/null 2>&1
mark "dmesg ring cleared after prewindow snapshot"

systemctl stop lmchat.service nvidia-persistenced.service netdata.service
mark "services stopped"
pat='forks/prismml-sm70-kernels-native/llama-server'
for i in $(seq 1 30); do
  pids=$(pgrep -f "$pat" || true)
  [ -z "$pids" ] && break
  [ "$i" = 1 ] && kill -TERM $pids 2>/dev/null
  [ "$i" = 4 ] && kill -KILL $pids 2>/dev/null
  sleep 1
done
used=99999
for i in $(seq 1 30); do
  used=$(nvidia-smi --query-gpu=memory.used --format=csv,noheader,nounits -i 1 2>/dev/null | tr -d ' ')
  [ -n "${used:-}" ] && [ "$used" -lt 1000 ] && break
  sleep 1
done
mark "gpu1_used=${used:-?}"

rmmod nvidia_drm 2>/dev/null; mark "rmmod drm rc=$?"
rmmod nvidia_modeset 2>/dev/null; mark "rmmod modeset rc=$?"
sleep 1

echo "$BDF" > /sys/bus/pci/drivers/nvidia/unbind 2>/dev/null
mark "unbind stock rc=$?"
sleep 2
insmod kernel-open/nvidia_rs.ko \
  pci_target=$BDF \
  volt_groups=1 volt_init=1 volt_set_late=1 volt_sanity=0 \
  volt_wait_us=2000000 \
  v100_pmu_power=0 v100_pmu_copyout=0 \
  v100_p0_volt_uv=$TARGET_UV volt_auto=0 v100_p0_gpc_ndiv=172 \
  v100_volt_test_vector=0 v100_volt_live_vector=1 v100_volt_noop=1 \
  runtime_engines=1
mark "insmod rc=$?"
sleep 3
mark "rs loaded: $(lsmod | grep nvidia_rs | tr '\n' ' ')"

timeout -k 5 300 python3 tools/rmapi_namespace_launcher.py \
  --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=$BDF -- nvidia-smi 2>&1 | tail -8
mark "launcher rc=$?"
sleep 4
dmesg -T > "$QA/w3a-dmesg-$STAMP.log" 2>/dev/null
mark "alarm: $(dmesg | grep -E '414300ff|41430076' | tail -3 | tr '\n' ' ')"
mark "cmd: $(dmesg | grep -E 'CMDSTEP|VOLT|P0 boost' | tail -20 | tr '\n' '|')"
mark "faults: $(dmesg | grep -E 'AER|Xid' | tail -4 | tr '\n' '|')"

if dmesg | grep -q "414300ff dead0007"; then
  mark "DEAD0007: no stock rebind, no warm reboot; leaving GPU1 unbound"
  exit 3
fi

# Teardown in the order the rebind hazard requires: unbind the fork first.
timeout 60 sh -c "echo $BDF > /sys/bus/pci/drivers/nvidia_rs/unbind" 2>/dev/null
mark "unbind rs rc=$?"
rmmod nvidia_rs 2>/dev/null; mark "rmmod rs rc=$?"
if dmesg | grep -q "414300ff dead0007"; then
  mark "DEAD0007 after rs unload: no stock rebind, no warm reboot; leaving GPU1 unbound"
  exit 3
fi
# The stock driver's per-device rebind after an unbind NULL-derefs the
# kernel on this platform (0000:02:00.0, 2026-12-05 10:23:59). Do not
# rebind by default: leave the card unbound and restore it with a full
# PSU cold boot. REBIND_STOCK=1 opts back into the old path.
if [ "${REBIND_STOCK:-0}" = "1" ]; then
  echo "$BDF" > /sys/bus/pci/drivers/nvidia/bind 2>/dev/null; mark "rebind stock rc=$?"
  sleep 2
  modprobe nvidia_modeset 2>/dev/null; modprobe nvidia_drm modeset=1 2>/dev/null
  if dmesg | grep -q "414300ff dead0007"; then
    mark "DEAD0007 after stock rebind: cold boot required; not starting lmchat"
    exit 3
  fi
  systemctl start nvidia-persistenced.service netdata.service lmchat.service 2>/dev/null
else
  mark "stock rebind disabled (known kernel NULL deref): GPU1 stays unbound; cold boot required to restore"
  systemctl start nvidia-persistenced.service netdata.service 2>/dev/null
fi
mark "rollback gpu1=$(nvidia-smi --query-gpu=memory.used --format=csv,noheader,nounits -i 1 2>/dev/null | tr -d ' ')"
mark "W3A end"
