#!/bin/sh
# W14: raw unit-0x0c client group + Perf Load before the VFE enable.
#
# W14 replays the full origin INIT client block (captured through VFIO on
# this card). The unit-0x0c group (0x410 bytes at super-surface 0x43a60)
# and the InfoROM block at 0x3ba60 are embedded in the module and uploaded
# raw; the seed is the 22-group seed 81960481. The stock order is PERF 2
# then the class-0x19 load (trace posts 37/38), and W13's failure was the
# missing unit-0x0c group, not the order. The runtime tick sends
# VFE_INVALIDATE and replays the full stock start sequence; the class-5
# curve then becomes valid and stock_vf_change sends the five-command
# change. v100_vf_ndiv is the test-only 0644 ladder knob; the tick follows
# it at once, so this window does not need a reload (and therefore a cold
# boot) between steps.
set -u
export RTK_DISABLED=1
BDF=0000:03:00.0
NDIVS=${NDIVS:-"74 120 150 170 184"}
STEP_WAIT=${STEP_WAIT:-8}
QA=/home/master/.cache/driver-qa
STAMP=$(date +%Y%m%d-%H%M%S)
LOG=$QA/w14-$STAMP.log
exec >>"$LOG" 2>&1
mark() { echo "$(date +%H:%M:%S) $*"; sync; }
notes() {
  dmesg | grep -E 'bringup note (535600|564f0|414300ff)|PMU CMDSTEP' | tail -40 | tr '\n' '|'
}

cd /home/master/nvdriver-voyager || exit 1
mark "W14 start boot=$(uptime -s) ndivs='$NDIVS' seed=$(sha256sum /lib/firmware/nvidia-rs/pmu-seed/0000-03-00.0.bin | cut -d' ' -f1) module=$(sha256sum kernel-open/nvidia_rs.ko | cut -d' ' -f1)"
/home/master/sm70-guard.sh >/dev/null 2>&1 && mark "guard PASS" || mark "guard FAIL"
mark "ecc baseline gpu1: $(nvidia-smi --query-gpu=ecc.errors.corrected.aggregate.total,ecc.errors.uncorrected.aggregate.total --format=csv,noheader -i 1 2>&1 | tr '\n' ' ')"
sudo -n dmesg -T > "$QA/w5-prewindow-$STAMP.log" 2>/dev/null
if sudo -n dmesg | grep -q "414300ff dead0007"; then
  mark "DEAD0007 ALREADY SET: refuse"
  exit 2
fi
if lsmod | grep -q "^nvidia_rs"; then
  mark "nvidia_rs already loaded: cold power off required; refuse"
  exit 4
fi
sudo -n dmesg -C >/dev/null 2>&1
mark "dmesg ring cleared"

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

cp analysis/closed-driver-580/seed-w14.bin /lib/firmware/nvidia-rs/pmu-seed/0000-03-00.0.bin
mark "seed installed: $(sha256sum /lib/firmware/nvidia-rs/pmu-seed/0000-03-00.0.bin | cut -d' ' -f1)"
rmmod nvidia_drm 2>/dev/null; mark "rmmod drm rc=$?"
rmmod nvidia_modeset 2>/dev/null; mark "rmmod modeset rc=$?"
sleep 1

echo "$BDF" > /sys/bus/pci/drivers/nvidia/unbind 2>/dev/null
mark "unbind stock rc=$?"
sleep 2
insmod kernel-open/nvidia_rs.ko \
  pci_target=$BDF \
  v100_pmu_seed=1 v100_pmu_vfe_enable=1 v100_vfe_invalidate=1 \
  v100_vf_ndiv=74 v100_p0_gpc_ndiv=74 v100_p0_gpc_max_ndiv=204 \
  v100_p0_rail_extra_uv=0 v100_vf_period=1 v100_vf_settle=1 \
  volt_groups=0 volt_init=0 volt_set_late=0 volt_auto=0 \
  v100_p0_volt_uv=0 v100_pmu_power=0 v100_pmu_copyout=0 \
  runtime_engines=1
mark "insmod rc=$?"
sleep 3
mark "rs loaded: $(lsmod | grep nvidia_rs | tr '\n' ' ')"

timeout -k 5 300 python3 tools/rmapi_namespace_launcher.py \
  --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=$BDF -- nvidia-smi 2>&1 | tail -10
mark "launcher rc=$?"
mark "after first open: $(notes)"
# The six interleaved requests (stages 0x300-0x305) and the class-0x19
# load (0x340) must all be accepted. PERF 2 at INIT is stage 0x21d.
bad=$(dmesg | grep -E 'bringup note 564f0(30[0-5]|340)' | awk '$8 != "00000000"' | tail -5)
if [ -n "$bad" ]; then
  mark "INTERLEAVED INIT COMMAND FAILED: $bad"
  mark "STOP: the raw INIT client replay did not match the origin"
  echo "$BDF" > /sys/bus/pci/drivers/nvidia_rs/unbind 2>/dev/null
  rmmod nvidia_rs 2>/dev/null
  exit 6
fi
vfe2=$(dmesg | grep 'bringup note 564f021d' | tail -1)
case "$vfe2" in
  *" 00000000") mark "INIT PERF 2 accepted: $vfe2" ;;
  *) mark "INIT PERF 2 REJECTED: $vfe2"
     mark "STOP: the interleaved block did not establish the VFE state"
     echo "$BDF" > /sys/bus/pci/drivers/nvidia_rs/unbind 2>/dev/null
     rmmod nvidia_rs 2>/dev/null
     exit 7 ;;
esac
# Read-only surface check: the runtime 0x14 descriptor selects the group by
# class, so the class-0x1c surface must already hold the stock header. If
# this is empty/zero, the runtime post has no populated surface to read.
surface=$(python3 - <<'PY'
import mmap, os
try:
    fd = os.open('/sys/bus/pci/devices/0000:03:00.0/resource3', os.O_RDONLY)
    try:
        m = mmap.mmap(fd, 0x207a00, mmap.MAP_SHARED, mmap.PROT_READ, offset=0x8000)
        print(m[0x1d1130:0x1d1140].hex())
    finally:
        os.close(fd)
except Exception as e:
    print('ERR:%s' % e)
PY
)
mark "group0 surface=$surface"
mark "alarm: $(dmesg | grep -E '414300ff|Xid|AER' | tail -3 | tr '\n' ' ')"

# The runtime tick starts the VFE on its first pass. Give it several periods.
sleep "$STEP_WAIT"
mark "runtime notes: $(notes)"
inv=$(dmesg | grep 'bringup note 564f04f0' | tail -1)
case "$inv" in
  *" 00000000") mark "VFE_INVALIDATE accepted: $inv" ;;
  "") mark "VFE_INVALIDATE note absent (runtime did not reach it)"
     mark "STOP: the runtime tick did not send the invalidate; no ladder"
     echo "$BDF" > /sys/bus/pci/drivers/nvidia_rs/unbind 2>/dev/null
     rmmod nvidia_rs 2>/dev/null
     exit 8 ;;
  *) mark "VFE_INVALIDATE REJECTED: $inv"
     mark "STOP: invalidate returned an error before the ladder"
     echo "$BDF" > /sys/bus/pci/drivers/nvidia_rs/unbind 2>/dev/null
     rmmod nvidia_rs 2>/dev/null
     exit 8 ;;
esac
if dmesg | grep -q "414300ff dead0007"; then
  mark "DEAD0007 after runtime start: leave GPU1 unbound; cold boot required"
  exit 3
fi
curve=$(dmesg | grep 'bringup note 535600ef' | tail -1)
case "$curve" in
  *" 00000001") mark "EMPTY CLASS-5 CURVE after runtime start: $curve"
     mark "STOP: the VFE did not load the curve; no ladder"
     echo "$BDF" > /sys/bus/pci/drivers/nvidia_rs/unbind 2>/dev/null
     rmmod nvidia_rs 2>/dev/null
     exit 6 ;;
esac
if dmesg | grep -qE "535600f1"; then
  mark "RUNTIME VFE START FAILED: $(dmesg | grep -E '535600f1' | tail -2 | tr '\n' ' ')"
  mark "STOP: the runtime 0x14 group posts did not make PERF 2 accepted; no ladder"
  echo "$BDF" > /sys/bus/pci/drivers/nvidia_rs/unbind 2>/dev/null
  rmmod nvidia_rs 2>/dev/null
  mark "teardown rc=$?; cold boot required"
  exit 5
fi

rc=0
for n in $NDIVS; do
  mark "ladder ndiv=$n"
  echo "$n" > /sys/module/nvidia_rs/parameters/v100_vf_ndiv 2>/dev/null
  mark "write v100_vf_ndiv=$n rc=$?"
  sleep "$STEP_WAIT"
  mark "ndiv=$n notes: $(notes)"
  mark "ndiv=$n alarm: $(dmesg | grep -E '414300ff|Xid|AER' | tail -2 | tr '\n' ' ')"
  if dmesg | grep -q "414300ff dead0007"; then
    mark "DEAD0007 at ndiv=$n: stop ladder"
    rc=3; break
  fi
  if dmesg | grep -qE "535600e1|535600f1"; then
    mark "TICK ERROR at ndiv=$n: $(dmesg | grep -E '535600e1|535600f1' | tail -2 | tr '\n' ' ')"
    rc=6; break
  fi
  if dmesg | grep -qE 'Xid|AER'; then
    mark "FAULT at ndiv=$n: stop ladder"
    rc=4; break
  fi
done

mark "final notes: $(notes)"
mark "final alarm: $(dmesg | grep -E '414300ff|Xid|AER' | tail -3 | tr '\n' ' ')"

# Teardown: the fork first, never the stock rebind (known kernel NULL deref).
timeout 60 sh -c "echo $BDF > /sys/bus/pci/drivers/nvidia_rs/unbind" 2>/dev/null
mark "unbind rs rc=$?"
rmmod nvidia_rs 2>/dev/null; mark "rmmod rs rc=$?"
if dmesg | grep -q "414300ff dead0007"; then
  mark "DEAD0007 after rs unload: no stock rebind, no warm reboot; cold boot required"
  exit 3
fi
mark "stock rebind disabled (known kernel NULL deref): GPU1 stays unbound; cold boot required to restore"
systemctl start nvidia-persistenced.service netdata.service 2>/dev/null
mark "W14 end rc=$rc"
exit $rc
