#!/bin/sh
# W26 first-open window: cold boot -> free the route via the switchboard ->
# tools/w24-args.sh (W25 header + W26 GET) -> evidence summary.
#
# Never touches lmchat.service. Refuses if the card is not fresh (dead0007 or
# nvidia_rs loaded) or if GPU1 is still busy after the model stop.
set -u
export RTK_DISABLED=1
BDF=0000:03:00.0
QA=/home/master/.cache/driver-qa
STAMP=$(date +%Y%m%d-%H%M%S)
LOG=$QA/w26-window-$STAMP.log
exec >>"$LOG" 2>&1
mark() { echo "$(date -Is) $*"; sync; }

cd /home/master/nvdriver-voyager || exit 1
mark "W26 window start boot=$(uptime -s)"
if sudo -n dmesg | grep -q "414300ff dead0007"; then
  mark "DEAD0007 ALREADY SET: cold boot required; refuse"
  exit 2
fi
if lsmod | grep -q "^nvidia_rs"; then
  mark "nvidia_rs already loaded: cold boot required; refuse"
  exit 4
fi
drv=$(readlink /sys/bus/pci/devices/$BDF/driver 2>/dev/null || true)
case "$drv" in
  *nvidia) ;;
  *) mark "GPU1 driver='$drv', not stock nvidia; refuse"; exit 5 ;;
esac

# Free the route through the switchboard; lmchat stays active.
mark "POST /api/stop"
curl -sS -m 30 -X POST http://127.0.0.1:8765/api/stop || mark "api/stop failed"
used=""
for i in $(seq 1 90); do
  used=$(timeout 10 nvidia-smi --query-gpu=memory.used --format=csv,noheader,nounits -i 1 2>/dev/null | tr -d ' ')
  [ -n "${used:-}" ] && [ "$used" -lt 1000 ] && break
  sleep 2
done
mark "gpu1_used=${used:-?}"
if [ -z "${used:-}" ] || [ "$used" -ge 1000 ]; then
  mark "GPU1 still busy; refuse"
  exit 6
fi

sudo -n env NDIVS=74 STEP_WAIT=10 sh tools/w24-args.sh
rc=$?
mark "w24 rc=$rc"
mark "=== header d0..d3 ==="
sudo -n dmesg | grep -E "bringup note 535600d[0-3]" | tail -4
mark "=== SSMD counts 2f/8f ==="
sudo -n dmesg | grep -E "bringup note 535600(2f|8f)" | tail -4
mark "=== args/readback 120..14b ==="
sudo -n dmesg | grep -E "bringup note 535601(2[0-9a-f]|3[0-7]|4[0-9a-f])" | tail -50
mark "=== INIT stages 564f0 ==="
sudo -n dmesg | grep -E "bringup note 564f0" | tail -30
mark "=== alarm ==="
sudo -n dmesg | grep -E "414300ff|Xid|AER" | tail -5
sudo -n dmesg > "$QA/w26-dmesg-$STAMP.log"
mark "=== verdict ==="
python3 tools/w26-verdict.py "$QA/w26-dmesg-$STAMP.log"
sudo -n systemctl start nvidia-persistenced.service netdata.service 2>/dev/null
mark "monitor services restart rc=$?"
mark "W26 window end rc=$rc"
exit $rc
