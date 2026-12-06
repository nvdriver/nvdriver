#!/bin/sh
# Read-only overnight telemetry for the V100 box.
# No nvidia_rs, no first open, no VFIO/rebind, no route change:
# every line here is a stock-driver query or a /proc/sysfs read.
set -u
LOG=/home/master/.cache/driver-qa/overnight-20261205.log
{
  date -Is
  uptime
  nvidia-smi --query-gpu=index,uuid,pstate,temperature.gpu,power.draw,clocks.sm,clocks.mem,memory.used,memory.total,ecc.errors.corrected.aggregate.total,ecc.errors.uncorrected.aggregate.total --format=csv,noheader 2>&1
  for b in 0000:02:00.0 0000:03:00.0; do
    printf '%s -> ' "$b"
    readlink "/sys/bus/pci/devices/$b/driver" 2>/dev/null || echo none
  done
  printf 'dead0007 '
  sudo -n dmesg 2>/dev/null | grep -c "414300ff dead0007" || true
  printf 'tainted '
  cat /proc/sys/kernel/tainted 2>/dev/null || true
  echo "---"
} >> "$LOG" 2>&1
