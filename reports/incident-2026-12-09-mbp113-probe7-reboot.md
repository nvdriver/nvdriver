# Incident 2026-12-09 — mbp113 rebooted during Kepler DRM probe #7

Host: mbp113 (`10.10.5.74`, MacBook Pro, GK107M `0000:01:00.0`).
Severity: machine rebooted; no data loss; nouveau and the desktop came back by
themselves. This is the second probe-induced reboot on this host (the first is
`reports/incident-2026-12-08-mbp113-probe6-reboot.md`).

## Timeline (MSK, from `/root/kepler-drm.log` and the console-side checks)

- 04:20 — manual reachability/health check. `taint=12801`, nouveau bound,
  `graphical.target=active`. **`ps -eo pid,ppid,user,stat,tty,comm` showed
  `gnome-shell` (pid 2355) in state `Dsl`** before any probe ran. `lsof
  /dev/dri/*` showed systemd, systemd-logind, gnome-remote-desktop,
  gnome-shell and Xwayland holding `card0`/`renderD128`. The old boot's
  session was already partly wedged on the GPU.
- 04:21:55 — `gists/kepler_drm_bringup.sh` (then probe #7) started detached.
  Preflight: taint 12801, driver `nouveau`, graphical target active, and no
  `D`-state task matching `nv_open_q|nvidia` (the preflight did not look for
  any other D-state task).
- 04:21:56 — `systemctl isolate multi-user.target` reported graphical target
  inactive after 0 s; the script's "graphical processes gone after 1s" gate
  passed.
- 04:21:56 — safety net armed (`hung_task_panic=1`, `panic=30`,
  `panic_on_oops=1`), `sync`, marker written to `/dev/kmsg`.
- 04:21:57 — `insmod nvidia_rs.ko` (rc 0) and `insmod nvidia_rs_modeset.ko`
  (rc 0) ran **while nouveau still owned the GPU**; the module nodes were
  created.
- 04:21:57 — the script wrote `0000:01:00.0` to
  `/sys/bus/pci/drivers/nouveau/unbind`. **The log ends there** (no `unbind
  rc=`, no further line).
- 04:22:20 (±) — inferred kernel oops; `panic_on_oops=1` + `panic=30`
  restarted the machine. `journalctl -b -1` is unavailable (no persistent
  journal) and `/sys/fs/pstore` is empty, so the oops text is lost.
- 04:22:52 — machine back (new boot ID `0e6a7b61…`, `up 1 min` at 04:23:52).
  Post-boot: `taint=12801`, nouveau bound, `graphical.target=active`,
  `card0-eDP-1` connected.

A hung-task panic cannot explain this reboot time: `hung_task_timeout_secs`
was 120 s and the machine was back within ~55 s of the unbind.

## The successful control run, minutes later, in the new boot

At ~04:25, with the desktop freshly restarted by the reboot:

1. `systemctl isolate multi-user.target`
2. `loginctl terminate-session c1` (already gone) and
   `systemctl stop user@1000.service`
3. verified **no** `gnome-shell`/`Xwayland`/`mutter`/`gsd-*`/`gnome-remote`,
   **no** `fuser /dev/dri/*` holders, taint 12801
4. `echo 0000:01:00.0 > .../nouveau/unbind` → rc 0, `/dev/dri/card0` gone
5. only then `insmod nvidia_rs.ko` → bound (`driver: nvidia_rs`)
6. `insmod nvidia_rs_modeset.ko`, `insmod nvidia_rs_drm.ko modeset=1 fbdev=1`
   → `card0`, `fb0`, `nvidia-drmdrmfb`, fbcon takeover, writable fb0 mmap
7. cleanup: rmmod drm/modeset, unbind nvidia_rs, rmmod, rebind nouveau,
   `systemctl start graphical.target` — all rc 0, driver `nouveau`,
   `graphical.target=active`, taint unchanged.

## What differs between the failing and the successful run

| probe #7 (rebooted) | control run (clean) |
| --- | --- |
| `nvidia_rs` + `nvidia_rs_modeset` loaded **before** the nouveau unbind | nouveau unbound **first**; no nvidia_rs module loaded |
| only `graphical.target` isolated, the user manager and its session left running | `user@1000.service` stopped, no `/dev/dri` holder, no `D` task |
| old boot had a `D`-state `gnome-shell` and `/dev/dri` held by a half-dead session | freshly booted, healthy session |

Loading the modules first is only a difference in module state: `nv_rs_probe`
cannot bind while nouveau owns the PCI device, and `nv_rs_pci_open` refuses a
device whose `pdev->driver` is not `nvidia_rs`. The stronger suspect is the
old boot's wedged session: `gnome-shell` was in `D` state and had GPU file
descriptors open, and the "graphical processes gone" gate only waited for the
process names to disappear. An unbind under that state is exactly the failure
mode of the 2026-12-08 incident. Both factors are now gated in the script.

## Changes made to the probe script

`gists/kepler_drm_bringup.sh` now, before touching nouveau:

- refuses to run if a GPU/graphical client is in `D` state (by process name,
  or by holding a `/dev/dri`/`/dev/nvidia*` descriptor), and refuses if any
  other `D` state persists for 15 s. A `udev-worker` parked briefly in
  `synchronize_rcu_normal` is not a GPU client and used to trip a blanket
  "any `D` task" check at random; the precise gate keeps the 2026-12-08
  failure mode hard-failing,
- stops every non-root `user@<uid>.service` after the graphical-target
  isolate and waits for the compositor's helper processes to disappear,
- refuses to continue if `fuser /dev/dri/*` still reports a holder,
- unbinds nouveau **before** loading any nvidia_rs module,
- writes the unbind through `timeout 60`,
- waits for `/dev/dri/card0` to disappear and checks `/proc/fb` before
  insmod.

Never reorder the unbind and the insmod back to the probe #7 order.

## Host note: transient `udev-worker` D states are not ours

After the probe runs, `ps` periodically shows a `(udev-worker)` in `D` state
parked in `synchronize_rcu_normal`, for a few seconds up to about a minute,
then it disappears. This happens with `nvidia_rs` unloaded and `nouveau`
bound, so it is not a leftover of the probe. The same boot also logs an
unrelated i915 PC8 runtime-suspend `WARNING`
(`hsw_enable_pc8`/`intel_display_power.c:1400`, taint `[W]` already set
before the probe), and the host is an Apple MacBookPro11,3 where the i915
runtime-PM path is known to be rough. The probe gates therefore no longer
stop on *any* `D` task:

- a GPU/graphical client in `D` (by name, or holding a `/dev/dri` or
  `/dev/nvidia*` fd) still stops the probe immediately — that is the
  2026-12-08 failure mode;
- any other `D` task must clear within 15 s, otherwise the probe stops.

This is a gate refinement, not a relaxation of the unbind ordering or the
session checks.
