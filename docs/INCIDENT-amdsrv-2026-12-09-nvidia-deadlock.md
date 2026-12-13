# Incident 2: amdsrv NVIDIA 470 driver deadlock during the ggml patch test

Date: 2026-12-09 (second incident on this host; see `INCIDENT-amdsrv-2026-12-09.md`
for the first).
Host: `amdsrv`, `192.168.4.5`, Ubuntu 24.04.2, kernel `6.8.0-58-generic`, bare metal.

## Summary

The ggml timeline-semaphore patch was applied and built cleanly. Testing it on the
GTX 770 deadlocked the **NVIDIA 470 kernel driver** in a way that cannot be
recovered from userspace: the driver's own `nv_queue` kthread takes a raw spinlock
and then blocks on a mutex, and every other task that touches the driver piles up
behind it in D state.

This is a **driver bug, not a ggml bug**: the patch is what was being tested, and
the deadlock is inside `nvidia.ko`, in `os_acquire_mutex` under `rm_execute_work_item`.

## Evidence

`dmesg` shows the driver's own kthread as the lock owner:

```
INFO: task nv_queue:2466 blocked for more than 245 seconds.
  <TASK>
  __schedule+0x27c/0x6b0
  schedule+0x33/0x110
  schedule_timeout+0x157/0x170
  ___down_common+0xfd/0x160
  __down_common+0x22/0xd0
  down+0x54/0x80
  os_acquire_mutex+0x3c/0x70 [nvidia]
  _nv035359rm+0xc/0x30 [nvidia]
  ? _nv035351rm+0x15/0x20 [nvidia]
  ? _nv036195rm+0x18d/0x1c0 [nvidia]
  ? _raw_spin_lock_irqsave+0xe/0x20      <-- spinlock held here
  ? _nv041010rm+0x60/0x280 [nvidia]
  ? rm_execute_work_item+0x56/0x120 [nvidia]
  ? os_execute_work_item+0x4a/0x70 [nvidia]
  ? _main_loop+0x7f/0x140 [nvidia]
  ? kthread+0xef/0x120
```

**Hypothesis: a lock-order inversion.** `nv_queue` is shown acquiring a raw
spinlock (`_raw_spin_lock_irqsave`) and then blocking on a semaphore/mutex
(`os_acquire_mutex` -> `down`), while every other caller of the same mutex
blocks behind it:

```
INFO: task zonos3-server:488212 blocked for more than 122 seconds.
  os_acquire_mutex+0x3c/0x70 [nvidia]
  ... rm_cleanup_file_private -> nvidia_close_callback -> nvidia_close
  ... rm_ioctl -> nvidia_ioctl -> nvidia_frontend_unlocked_ioctl
```

Note the second stack: it is in `nvidia_close`, i.e. **closing** the device
triggers the deadlock. The 470 driver cannot complete a close once the work
queue is stuck.

**What the stack does and does not establish.** It shows `nv_queue` blocked in
`down` and shows other threads blocked behind the same mutex, and it shows a
spinlock acquisition immediately above the block. It does **not** show that
the blocked thread still *holds* that spinlock -- the spinlock frame is
marked uncertain -- and it does not establish a reverse lock order from
another thread. So the inversion is the most plausible reading of the trace,
not a proven one: a definitive diagnosis needs evidence of lock ownership and
of the acquisition order on both sides.

State after the deadlock:

```
$ ps -eo pid,stat,comm | awk '$2 ~ /D/'
  2466 D    nv_queue
467767 D    zonos3-server
488212 Ds   zonos3-server
509900 D    nvidia-smi
```

All four are in **D state** (uninterruptible sleep). They cannot be killed by a
signal. `nvidia-smi` itself hangs, and `vulkaninfo` hangs too, because the NVIDIA
ICD's device open blocks on the same mutex. The host becomes unreachable for any
work that touches the NVIDIA GPU, and `nvidia-smi`/NVML calls hang rather than
fail.

This is the same failure class the repository's `AGENTS.md` describes for
`geodd03` on 2026-11-18/19: "the original `nvidia` driver then failed its next
first open and crashed in its own cleanup path" and "Never reset a GPU through
sysfs".

## Trigger

The sequence that produced it:

1. `run-remote.sh` with `ZONOS3_VK_DEVICE=0` started the server on the GTX 770.
2. The server's **first** action on the NVIDIA device is the patched probe: create
   a timeline semaphore, submit a command buffer signalling it, then
   `vkWaitSemaphores`.
3. That submit fails with `VK_ERROR_DEVICE_LOST` (already established: the
   NVIDIA 470 Kepler Vulkan timeline-semaphore implementation is broken).
4. The probe then calls `vkWaitSemaphores`, which blocks for ~2 s and returns
   `-4`.
5. The device is now in a failed state, and the driver's cleanup/close path
   deadlocks on the mutex.

**The probe is still the trigger**, even though the patch was supposed to prevent
the broken path from being used. The patch correctly detects the failure and
falls back, but detection happens *after* the broken submit has already been
issued, and that submit is what poisons the driver's state.

## Correction to the approach

A runtime probe that *uses* the broken feature cannot work: the probe itself
triggers the fault. The capability has to be established **without** performing
the operation that fails.

Options, in order of preference:

1. **Do not probe. Gate on the entry points only.** ggml already has the
   information it needs: if the driver does not expose
   `vkGetDeviceProcAddr(dev, "vkWaitSemaphores")`, the feature cannot be used.
   RADV does not expose it, so ggml takes the binary-semaphore path; NVIDIA does
   expose it, so ggml takes the timeline path. This is exactly the distinction
   that already makes RADV work.
   - Does not help NVIDIA: NVIDIA *does* expose the entry points and they are
     broken. But it avoids issuing the failing submit.
2. **Probe the entry points and the feature bit, never the behaviour.** Use
   `vkGetPhysicalDeviceFeatures2` with a chained
   `VkPhysicalDeviceTimelineSemaphoreFeatures` and inspect its
   `timelineSemaphore` member. Also check the presence of the device-level
   entry points. No submit, no wait, no risk.
   - **This is not sufficient on its own.** On the NVIDIA 470 driver both
     checks *pass*: it reports `timelineSemaphore=true` from
     `VkPhysicalDeviceTimelineSemaphoreFeatures` and it does export the
     device-level entry points. A gate built only on those two
     would therefore admit this very driver, and the next timeline submit
     would reproduce the device loss and the close-path deadlock.
   - The gate needs a **driver-identity exclusion ahead of the capability
     checks**, so that this driver can never reach a timeline submit or wait
     at all. PCI vendor and device ID select the physical card, but do not
     identify the driver: the same GTX 770 also runs NVK. Use the driver's
     self-reported identity and version instead -- for example
     `VkPhysicalDeviceDriverProperties.driverName`, `driverInfo`, and
     `VkPhysicalDeviceProperties.driverVersion` obtained through
     `vkGetPhysicalDeviceProperties2` -- before consulting the feature bit
     or the entry points.
3. **Do not issue a behavioural probe on the production host.** A scratch
   queue does not make the broken submit safe, and a fenced timeout only
   bounds the observer's wait; it neither cancels the submission nor unblocks
   the queue. The submit itself is the poisoning step, and the driver
   deadlocks on *close*, not on the wait.

**Conclusion: option 2, extended with a driver-identity exclusion, is the
right fix.** The NVIDIA 470 Kepler driver must be treated as "timeline
semaphores unusable" without ever issuing a timeline submit, which means the
decision has to be made from non-behavioural metadata: driver identity and
version first, then capability information. On this driver the capability
information alone is not enough -- it reports `timelineSemaphore=true` and
exports the entry points -- so the
driver must additionally be excluded by identity before those checks are
consulted, and it must never reach a timeline submit or wait.

Additional consideration for the NVIDIA case specifically: even with a correct
gate, the 470 driver's `nvidia_close` path can deadlock, so any NVIDIA Vulkan
usage on this box carries the risk of wedging the host. On this host the NVIDIA
GPU is **not needed** — the AMD Kaveri provides RADV Vulkan 1.3 and Rusticl
OpenCL 3.0 and runs ZONOS3 faster than realtime.

## Recommended state for this host

- **Use the AMD Kaveri for Vulkan.** It works, it is faster, and it does not
  involve the closed NVIDIA driver.
- **Keep the NVIDIA driver for CUDA only** (sm_30 works, measured) and do not
  run Vulkan workloads on the GTX 770 with the 470 driver.
- If the NVIDIA Vulkan path is wanted later, it needs the *clean-room driver*,
  not the closed one. That is the argument for the Kepler target in
  `KEPLER_KAVERI_PLAN.md`: an open implementation owns its own semaphore and
  wait handling, and would not inherit this deadlock.

## Recovery

The driver deadlock is not recoverable from userspace: the lock owner is in D
state and cannot be signalled. The host needs a reboot to clear it. The AMD side
(`amdgpu`) is unaffected, because the deadlock is confined to `nvidia.ko`.

## Prevention

- A capability gate must never *exercise* the capability it is gating.
- Any test that touches a closed driver must assume the driver can deadlock and
  that a failure may be unrecoverable; run it on a host whose failure you can
  absorb, and never as the last action before leaving a machine unattended.
