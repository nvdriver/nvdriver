# Incident 2026-12-08 — mbp113 rebooted during Kepler probe #6

Host: mbp113 (`10.10.5.74`, MacBook Pro, GK107M `0000:01:00.0`).
Severity: machine rebooted; nothing lost, no data corruption, desktop back.

## Timeline (all times MSK, from the probe log and boot records)

- 16:34:23 — `gists/kepler_live_probe6.sh` started detached via ssh.
  Preflight clean: taint 12801, driver nouveau, graphical.target active,
  no D-state `nv_open_q`/`nvidia` task.
- 16:34:23 — `systemctl isolate multi-user.target` returned "inactive after
  0s" for `graphical.target`, but `ps` still listed `gnome-shell` and
  `gnome-shell-cal`. The script only *printed* those lines instead of
  stopping.
- 16:34:24 — safety net armed (`hung_task_panic=1 panic=30
  panic_on_oops=1`), `sync`, then (log lines lost — they were still in page
  cache) insmod of the probe module, unbind of nouveau, bind of nvidia_rs.
- ~16:34:30 — kernel oopsed; `panic_on_oops=1` + `panic=30` rebooted the
  machine. `journalctl -b -1` is unavailable (no persistent journal), and
  `/sys/fs/pstore` is empty, so the oops text is gone.
- 16:35:15 — machine back up by itself (boot ID `644f5901…`).
- 16:37 — post-boot check: taint 12801 (baseline), nouveau bound,
  graphical.target and multi-user.target active, gnome-shell/Xwayland/mutter
  running, no D-state tasks, `nvidia_rs` not loaded.

## Root cause

The probe unbound `nouveau` while `gnome-shell` was still alive (the
`ps … grep gnome-shell` check printed the surviving processes but did not
abort). Tearing down nouveau's DRM device under a compositor that still holds
render/DRM fds is the failure mode; the resulting oops panicked the kernel
because the script had armed `panic_on_oops=1`.

Probe #5 had been safe only because its session was already isolated and it
logged `no graphical processes`; probe #6 added the isolate step and checked
too early.

## Prevention

1. `gists/kepler_live_probe6.sh` now **exits 8** (before touching nouveau) if
   any `gnome-shell`/`Xwayland`/`mutter` process survives, and waits up to 30 s
   for the session to go away after `isolate multi-user.target`.
2. Preferred probe method is now a read-only userspace BAR0 read
   (`gists/kepler_bar0_read.py`, mmap of `resource0`), which needs **no**
   unbind, no module load, and leaves the desktop alone. Experimental B3 reads
   ran this way before and after this incident with identical results.
3. Unbind-based probes stay limited to bring-up levels, and only with the
   hard guard above.

## Evidence

- `/root/kepler6.log` on mbp113 (truncated at the last pre-`sync` write).
- `boot ID 644f590167be4db595bd8ccd96d987fd` first entry 16:35:15.
- Probe #5 log (`evidence/kepler-470/live-probe-5.log`) shows the healthy
  pattern: `graphical.target inactive` **and** `no graphical processes`.
