#!/bin/bash
# Resize BAR1 to its maximum supported size on every NVIDIA GPU, then reload
# nvidia_rs. Note: nvidia_rs.ko already enables Resizable BAR1 in-driver by
# default (`enable_resizable_bar=1`); this script is for server boards whose
# firmware allocates only 256 MiB bridge windows at boot and needs a root-port
# remove + rescan so Linux rebuilds fresh bridge apertures.
#
# Some Turing boards advertise only 64-256 MiB until nvidia_rs has applied its BAR1 strap override: load it with
# `turing_bar1_straps=1` (modprobe.d) before this runs. The override survives the unload below; the driver
# re-applies it after a reset or resume.
#
# To go back, reboot. Loading a driver without the option is not enough: Linux keeps the large BAR1 assigned, and the
# next GPU reset leaves only 256 MiB of it working, which nothing then notices or repairs.
#
# What it kills and what it refuses:
#   - `fuser -k /dev/nvidia*` terminates EVERY process holding a GPU,
#     including a display server. For headless servers; on a desktop run from
#     a text console with the display manager stopped.
#     It does nothing without `--yes`, which confirms this.
#   - Refuses to remove any root-port subtree that contains non-NVIDIA devices
#     (NVMe, NIC, USB, etc.) unless RESIZE_BAR1_FORCE=1 is explicitly set.
#   - Verifies BAR1 was actually assigned at the new size in sysfs + dmesg
#     before reloading the driver.
#   - Loads only nvidia_rs again, not the display and UVM modules it unloaded
#     (it says which): how they are loaded depends on the desktop setup.
set -u

[ "$*" = --yes ] || {
  echo "usage: $0 --yes"
  echo "Stops nvidia-persistenced and kills every process that uses a GPU, a display server included, then unloads the"
  echo "driver and resizes BAR1. --yes confirms this."
  exit 2
} >&2

DRIVER_MOD=${NVDRIVER_MODULE:-nvidia_rs}

reload_driver() {
  modprobe "$DRIVER_MOD" || { echo "WARNING: modprobe ${DRIVER_MOD} failed" >&2; return 1; }
  # --no-block: when the boot service runs this, systemd starts persistenced only after this script has ended
  systemctl --no-block start nvidia-persistenced 2>/dev/null || true
}

# One run at a time, and none beside the desktop scripts (nv_rs_desktop_lock): a second run would save the first one's
# half-programmed BAR1 as the state to go back to.
exec 9> /run/nvidia-rs-desktop.lock && flock -n 9 || { echo "FATAL: another run or a desktop script is active"; exit 1; }

# A write to a full pipe or a stopped terminal would wait, with the driver unloaded, so the messages go to a file and are
# shown at the end.
LOG=/run/nvidia-rs-resize-bar1.log
echo "output goes to $LOG and is shown at the end"
exec 3>&1
exec > "$LOG" 2>&1 || { echo "FATAL: cannot write $LOG; nothing changed" >&3; exit 1; }
# From here to the end nothing may stop the script (Ctrl+C, a closed terminal or pipe): the driver is unloaded until the
# last step, and a GPU has memory decode off until the rescan.
trap '' INT TERM HUP PIPE
# Shown without the lock, and for 10 s at most if nobody reads. KILL: cat inherits the ignored TERM.
unloaded=""
trap '[ -z "$unloaded" ] || echo "NOTE: unloaded and not loaded again:$unloaded. Load them before a display manager or CUDA needs them."
  exec 9>&-; timeout --foreground -s KILL 10 cat "$LOG" >&3' EXIT

echo "== stopping GPU users, unloading driver =="
systemctl stop nvidia-persistenced 2>/dev/null
fuser -k /dev/nvidia* 2>/dev/null
sleep 2
for m in nvidia_drm nvidia_modeset nvidia_rs_modeset_bridge nvidia_rs_drm nvidia_rs_modeset nvidia_uvm nvidia_rs_uvm_bridge; do
  lsmod | grep -q "^$m " && rmmod "$m" && unloaded="$unloaded $m"
done
# nvidia_rs holds a reference on itself for every GPU it is bound to, so rmmod works only after the unbind. Not with a
# module on top of it that did not unload: that one still uses the GPU.
rs=/sys/bus/pci/drivers/nvidia_rs unbound=""
if [ -n "$(ls /sys/module/nvidia_rs/holders 2>/dev/null)" ]; then
  echo "FATAL: nvidia_rs is still used by: $(ls /sys/module/nvidia_rs/holders | tr '\n' ' ')"; exit 1
fi
device_id() { stat -L -c %i "/sys/bus/pci/devices/$1" 2>/dev/null; } # another one after a remove and rescan
for dev in "$rs"/*:*; do
  [ -e "$dev" ] || continue
  dev=${dev##*/} id=$(device_id "${dev##*/}")
  echo "$dev" > "$rs/unbind" && unbound="$unbound $dev=$id"
done
# work queued by the last clients drops its references a little later
for _ in $(seq 60); do
  [ "$(cat /sys/module/nvidia_rs/refcnt 2>/dev/null || echo 0)" = 0 ] && break
  sleep 0.5
done
for m in nvidia_rs nvidia nouveau; do
  lsmod | grep -q "^$m " && rmmod "$m"
done
for m in "${DRIVER_MOD}" nvidia nvidia_rs nouveau; do
  lsmod | grep -q "^${m} " || continue
  echo "FATAL: ${m} module still loaded"
  reloaded=0 replaced=""
  for dev in $unbound; do # loading the module would bind another GPU at the same address too
    [ -n "${dev#*=}" ] && [ "$(device_id "${dev%%=*}")" = "${dev#*=}" ] || replaced="$replaced ${dev%%=*}"
  done
  if [ -n "$replaced" ]; then
    echo "  not the GPU that was unbound:$replaced. nvidia_rs is not loaded again; check the GPUs, then load it by hand."
  elif [ -n "$unbound" ] && ! lsmod | grep -q '^nvidia_rs '; then
    if modprobe nvidia_rs; then
      reloaded=1
    else
      echo "WARNING: could not reload nvidia_rs"
    fi
  fi
  for dev in $unbound; do
    id=${dev#*=} dev=${dev%%=*}
    if [ -n "$id" ] && [ "$(device_id "$dev")" = "$id" ]; then
      # Reloading the module can bind the original GPU automatically.
      [ "$reloaded" = 1 ] && [ -e "$rs/$dev" ] && continue
      echo "$dev" > "$rs/bind" && continue
    fi
    echo "  $dev: not bound to nvidia_rs again"
  done
  exit 1
done

echo "== checking GPU root ports =="
ports=""
gpus=$(lspci -d 10de: -D | awk '$2 ~ /^(VGA|3D)/ {print $1}')
for dev in $gpus; do
  p=$(readlink -f "/sys/bus/pci/devices/$dev")
  port=$(echo "$p" | grep -o '[0-9a-f]\{4\}:[0-9a-f]\{2\}:[0-9a-f]\{2\}\.[0-9a-f]' | head -1)
  if [ -z "$port" ]; then
    echo "ABORT: no root port resolved for $dev; refusing to program or rescan."
    reload_driver
    exit 1
  fi
  case " $ports " in *" $port "*) ;; *) ports="$ports $port";; esac
done
echo "root ports:$ports"
if [ -z "$ports" ]; then
  echo "ABORT: no GPU root ports resolved; refusing to rescan."
  reload_driver
  exit 1
fi

# Refuse to remove a subtree that contains anything but NVIDIA functions
# (the GPU itself plus its audio/USB-C/UCSI companions on consumer boards).
foreign=""
for port in $ports; do
  while IFS= read -r -d '' d; do
    dev=$(basename "$(dirname "$d")"); vendor=$(cat "$d")
    [ "$vendor" = "0x10de" ] && continue
    foreign="$foreign $dev($vendor under $port)"
  done < <(find "/sys/bus/pci/devices/$port/" -mindepth 2 -name 'vendor' -print0 2>/dev/null)
done
if [ -n "$foreign" ] && [ "${RESIZE_BAR1_FORCE:-0}" != "1" ]; then
  echo "ABORT: non-NVIDIA devices share a GPU root port and would be removed too:$foreign"
  echo "       (set RESIZE_BAR1_FORCE=1 to proceed anyway). Reloading ${DRIVER_MOD} at the old BAR size."
  reload_driver
  exit 1
fi

echo "== programming Resizable BAR control (BAR1 -> max supported) =="
# $gpus: only the GPUs whose root ports were checked above and are removed below
python3 - $gpus <<'PY'
import os, struct, sys
from contextlib import ExitStack

def say(*words):
    # a full /run must neither stop the work nor change the exit status
    try:
        os.write(1, (' '.join(map(str, words)) + '\n').encode())
    except OSError:
        pass

def rd32(f, off):
    f.seek(off); return struct.unpack('<I', f.read(4))[0]

def wr32(f, off, val):
    f.seek(off); f.write(struct.pack('<I', val))

gpus = ['/sys/bus/pci/devices/' + bdf for bdf in sys.argv[1:]]

def open_config(dev):
    return open(dev + '/config', 'r+b', buffering=0)  # unbuffered: each read asks the device

def restore(dev, f, ident, cmd, bar1, undo):
    if rd32(f, 0) != ident or (undo and rd32(f, 4) & 0x2):
        raise OSError('not the GPU whose memory decode was turned off')
    for off, ctrl in undo:
        wr32(f, off, ctrl)
    if undo:  # without a size write BAR1 is unchanged, and memory decode may still be on
        wr32(f, 0x14, bar1[0]); wr32(f, 0x18, bar1[1])
    # sysfs does not report a write the device refused, and decoding a large BAR1 at the old address is worse than none
    if (rd32(f, 0x14), rd32(f, 0x18)) != bar1 or any((rd32(f, off) ^ ctrl) & 0x3F00 for off, ctrl in undo):
        raise OSError('the old BAR1 size or address does not read back')
    f.seek(4); f.write(struct.pack('<H', cmd))
    if (rd32(f, 4) ^ cmd) & 0x2:
        raise OSError('memory decode does not read back as before')

# A size write leaves BAR1's address undefined, and Linux has no window of the new size yet: memory decode stays off
# until the rescan assigns one. If any GPU fails there is no rescan, and all get their old size and address back.
ok, touched = True, []
def program(dev, files):
    name = dev.split('/')[-1]
    f = files.enter_context(open_config(dev))
    if rd32(f, 0) & 0xFFFF != 0x10DE or rd32(f, 8) >> 24 != 0x03:
        say(name, 'NO NVIDIA DISPLAY DEVICE ANY MORE'); return False
    off, rebar, seen = 0x100, None, set()
    while off and off not in seen:
        seen.add(off)
        hdr = rd32(f, off)
        if hdr in (0, 0xFFFFFFFF):
            break
        if hdr & 0xFFFF == 0x0015:
            rebar = off
            break
        off = (hdr >> 20) & 0xFFC
    if rebar is None:
        say(name, 'NO REBAR CAPABILITY'); return False
    cmd = rd32(f, 4) & 0xFFFF
    bar1 = rd32(f, 0x14), rd32(f, 0x18)
    undo = []
    touched.append((dev, f, rd32(f, 0), cmd, bar1, undo))
    f.seek(4); f.write(struct.pack('<H', cmd & ~0x2))  # memory decode off
    if rd32(f, 4) & 0x2:
        say(name, 'MEMORY DECODE STAYS ON'); return False
    done = False
    nbars = (rd32(f, rebar + 8) >> 5) & 0x7
    for i in range(nbars):
        cap_off = rebar + 4 + 8 * i
        ctl_off = rebar + 8 + 8 * i
        ctrl = rd32(f, ctl_off)
        if ctrl & 0x7 != 1:          # only the BAR1 entry
            continue
        sizes = rd32(f, cap_off) >> 4  # bit n = 2^n MiB supported
        if sizes == 0:
            say(name, 'EMPTY REBAR SIZE MASK')
            continue
        want = min(sizes.bit_length() - 1, 0x3F)  # largest supported size (6-bit field)
        undo.append((ctl_off, ctrl))
        wr32(f, ctl_off, (ctrl & ~0x3F00) | (want << 8))
        back = rd32(f, ctl_off)
        done = (back >> 8) & 0x3F == want
        say(name, f'BAR1 -> {1 << want} MiB:', 'OK' if done else 'WRITE MISMATCH')
    return done

with ExitStack() as files:
    for dev in gpus:
        try:
            ok = program(dev, files) and ok
        except (OSError, struct.error) as e:
            say(dev, 'FAILED:', e); ok = False
    restored = True
    if not ok:
        for gpu in touched:
            try:
                restore(*gpu)
            except (OSError, struct.error) as e:
                say(gpu[0], 'NOT RESTORED, memory decode stays off until a reboot:', e); restored = False
sys.exit(0 if ok else 3 if restored else 4)
PY
rc=$?
if [ $rc -ne 0 ] && [ $rc -ne 3 ]; then
  # Only 3 says that every GPU has its old size. Otherwise enabling one could turn its memory decode back on with a
  # BAR1 larger than the window Linux gave it.
  echo "ABORT: not confirmed that every GPU has its old BAR1 size. ${DRIVER_MOD} is not loaded; reboot before using the GPUs."
  exit 1
elif [ $rc -eq 3 ]; then
  echo "ABORT: ReBAR programming failed, nothing removed. Reloading ${DRIVER_MOD} at the old BAR size."
  reload_driver
  exit 1
fi

echo "== removing GPU root-port subtrees =="
bad=0 stuck=0
for port in $ports; do
  echo "  removing $port"
  echo 1 > "/sys/bus/pci/devices/$port/remove" || { echo "  $port: NOT REMOVED"; bad=1 stuck=1; }
done
sleep 2

echo "== rescanning PCI bus =="
echo 1 > /sys/bus/pci/rescan || { echo "  RESCAN FAILED"; bad=1 stuck=1; }
sleep 3

echo "== verifying BAR1 assignment =="
for dev in $gpus; do
  res="/sys/bus/pci/devices/$dev/resource"
  [ -r "$res" ] || { echo "  $dev: gone after rescan"; bad=1; continue; }
  read -r start end _ < <(sed -n 2p "$res")
  if [ "$start" = "0x0000000000000000" ] && [ "$end" = "0x0000000000000000" ]; then
    echo "  $dev: BAR1 NOT ASSIGNED (kernel could not fit it; enlarge the MMIO aperture in firmware)"; bad=1
  else
    echo "  $dev: BAR1 $(( ( end - start + 1 ) >> 20 )) MiB"
  fi
done
if dmesg | tail -200 | grep -q "BAR 1 .*can't assign; no space"; then
  echo "  dmesg: 'BAR 1 ... can't assign; no space' seen"; bad=1
fi
if [ $stuck -ne 0 ]; then
  # Linux still has the old window for a GPU that now has the large BAR1, or did not find the GPUs again.
  echo "FAIL: a root port was not removed or the rescan failed. ${DRIVER_MOD} is not loaded; reboot before using the GPUs."
  exit 1
fi
if [ $bad -ne 0 ]; then
  echo "FAIL: BAR1 resize did not take effect. A GPU named above has memory decode off, so ${DRIVER_MOD} cannot drive it"
  echo "      until a reboot. Loading ${DRIVER_MOD} for the others."
fi

echo "== reloading driver =="
reload_driver || bad=1
exit $bad
