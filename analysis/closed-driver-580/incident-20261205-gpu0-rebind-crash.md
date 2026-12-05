# Incident: stock driver rebind NULL-derefs the kernel (GPU 0000:02:00.0)

Date: 2026-12-05 10:23:59 UTC. Stock 580.178.04, kernel
`7.2.9-2-cachyos-server`. Card `0000:02:00.0`, UUID
`GPU-136cd86a-906c-ce5e-e32f-ba6ac0e9a6f9` (the pre-crash GPU0). The box
was cold-booted at 10:31:08 to recover.

## What was run

Read-only PMU ring capture on GPU0 across a stock unbind/bind:

- 10:23:56 tracer started (`tools/gv100_pmu_trace.py`, BAR2 read-only,
  polling the command rings).
- 10:23:57 `echo 0000:02:00.0 > /sys/bus/pci/drivers/nvidia/unbind`
  (rc 0).
- 10:23:58 `echo 0000:02:00.0 > /sys/bus/pci/drivers/nvidia/bind`
  (rc 0).
- 10:23:59 Xid 45 on `0000:02:00`, `nv_open_q`, channels
  `0x06000000`, `0x06000001`, `0x00000002`; then
  `BUG: kernel NULL pointer dereference, address 0x30`,
  supervisor read in kernel mode. Hard crash; no oops tail was persisted.

## After the cold boot

- `0000:03:00.0` (UUID `GPU-8e19c507...`, the former test card) came up
  healthy and the Bonsai 2.5 route loaded on it alone (16.8 GiB).
- `0000:02:00.0` was detached again: the resumed capture command re-ran
  at 10:31:50 and issued the unbind while `llama-server` held
  `/dev/nvidia1`; the driver logged
  `Attempting to remove device 0000:02:00.0 with non-zero usage count!`
  and the device now has no driver.
- `/dev/nvidia1` is stale; `llama-server` still holds it. Torch CUDA
  init returns error 101 (`invalid device ordinal`), so
  `torch.cuda.get_arch_list()` is `[]` and `sm70-guard.sh` reports a
  torch/sm_70 mismatch. The wheel itself is unchanged
  (`2.10.0+cu128`, `version.py` from Sep 29); this is a device-node
  artifact, not a stack change.

## Assessment

1. The stock driver's **per-device rebind after an unbind** is unsafe on
   this platform: Xid 45 during probe followed by a NULL deref.
2. The tracer's BAR2 polling across the unbind/bind is a contributing
   hazard (the removal disabled the BAR while the mapping was live) and
   is now forbidden.
3. The post-boot capture re-run was a process-hygiene failure: the
   crashed background command was resumed after the reboot and unbound
   the freshly loaded card while the route held its device node.
4. The unbind alone (no users, no tracer) has been safe in W3A/W4/W4B/
   W4C; the **bind** is the crash site.

## Policy changes (committed)

- `tools/w4-live.sh`, `w4b-live.sh`, `w3a-live.sh`, `w3b-live.sh` no
  longer rebind stock on teardown. They leave the test card unbound and
  print "cold boot required to restore". `REBIND_STOCK=1` is an explicit
  opt-in to the old, unsafe path.
- No BAR2/PMU capture tool may hold a mapping across an unbind/bind.
  Stock first-open captures are abandoned; the runtime oracle (PERF 2
  succeeds with status 0) is the usable data.
- A fork window's teardown leaves the route stopped and the card
  unbound; the box is restored by a full PSU cold boot.
- Do not leave background hardware commands running across a session
  boundary.

## Recovery

Full PSU cold boot (not a warm reboot). Then verify:

- `lspci` shows both `10de:1db6`; both bound to `nvidia`.
- `nvidia-smi -L` shows both V100s; `sm70-guard.sh` PASS (torch arch
  list contains `sm_70`).
- `dmesg` has no `414300ff dead0007`; route loads on both cards.

## Next hardware step

Skip the stock first-open capture. After recovery, run the tolerant
seed/start no-op on `0000:03:00.0` (`NDIV=74`, module `b7b7fb33`) with
the no-rebind teardown; only if it is clean, test the 1380 target in the
same module lifetime if possible, otherwise after another cold boot.
