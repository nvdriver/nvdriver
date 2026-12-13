# Incident: amdsrv (192.168.4.5) wedged by the timeline-semaphore probe

Date: 2026-12-09
Host: `amdsrv`, `192.168.4.5`, Ubuntu 24.04.2, kernel `6.8.0-58-generic`, bare metal.
Author: this session (agent).

**Status: host unreachable; needs a physical/IPMI power cycle.** All 14 docker
containers, ollama, netdata and the rest of the service set are down until it returns.

## What I did

I was confirming the root cause of the NVIDIA 470 Kepler Vulkan failure (see
`KEPLER_VULKAN_ROOTCAUSE.md`). The root cause was already proven by then; the
confirmation run was an extra measurement.

`/tmp/opencode/kepler-470/semtest.c` walks the Vulkan semaphore paths in order:
plain submit, binary-semaphore signal, **binary-semaphore wait**, timeline
signal, timeline wait.

Section C submits a command buffer that waits on a binary semaphore that is
**never signalled**, and then calls `vkQueueWaitIdle()`.

```c
VkSubmitInfo si3 = { ... };
si3.waitSemaphoreCount = 1;
si3.pWaitSemaphores = &bsem2;      /* never signalled */
qs(queue, 1, &si3, VK_NULL_HANDLE);
qwi(queue);                         /* vkQueueWaitIdle: NO timeout parameter */
```

`vkQueueWaitIdle` takes no timeout (`typedef VkResult (VKAPI_PTR *PFN_vkQueueWaitIdle)(VkQueue queue);`),
so the wait is unbounded by construction. The submitted work can never retire.

## Why this wedged the machine

1. The queue holds a submission that waits forever on a semaphore that is never
   signalled. The NVIDIA driver keeps the channel/semaphore wait outstanding.
2. The GPU therefore never reaches an idle state: it stays in **P0** at full
   clocks with a channel permanently blocked. A 170 W card in that state is
   immediately audible — **this is the high fan the user observed.** It is not a
   separate fault; it is the direct symptom of the blocked channel.
3. The 470 driver then holds internal locks (the RM/UVM channel state) while the
   submission is outstanding. Other processes that touch the driver — including
   `nvidia-smi`, `dockerd`'s NVIDIA runtime hook and anything opening
   `/dev/nvidia*` — block behind it. The box stopped answering on the network
   while the machine stayed powered (fan still running), which is why it vanished
   from ARP rather than disappearing from the network.

This is the same failure class the repository's `AGENTS.md` describes for
`geodd03`: a wedged NVIDIA driver taking down the whole host, where a normal
reboot may hang because systemd cannot stop a session holding the driver.

## What I should have done differently

- **Never used an unbounded wait in a probe.** `vkQueueWaitIdle` has no timeout;
  I should have used a fence with a finite timeout, or omitted section C
  entirely. The information it was meant to give (does a binary-semaphore wait
  work) was already implied by the successful RADV runs.
- **Kept the final confirmation run off the box that was already known to be
  fragile.** The root cause was already proven by `tlsprobe`/`tlscheck` and the
  ZONOS3 reproductions. The extra `semtest` matrix added little and carried the
  whole risk.
- **Never submitted work that waited on a semaphore which was never
  signalled.** A fenced, timed wait bounds only the observer's wait. It does
  not cancel the submission or prevent the queue from remaining blocked.
  Section C should have been omitted; if it is essential to a diagnostic,
  run it only on an isolated, sacrificial host that can be power-cycled.

## Recovery

Nothing was available to me remotely:

- `ping`/`ssh` to `192.168.4.5` fail ("No route to host"); ARP entry is
  `FAILED`. The machine is powered (fan running) but the network stack is not
  answering.
- The local network is healthy: `192.168.4.4` and `192.168.4.6` both respond,
  and `192.168.5.1/22` covers the `192.168.4.0/24` range, so this is the target
  host itself, not a routing problem.
- No BMC/IPMI: port 623 refused or unreachable on every address tried
  (`.5`, `.5:623`, `.100`-.175`, `.4`, `.6`, `.245`, `.254`, `.240`, `10.0.0.5`).
  `ipmitool` is not installed locally either.
- Not a local guest: `virsh list --all` on this host shows only
  `macOS/vm1/win10/win11/win7`, all shut off.
- `192.168.4.4` refuses SSH with a **host-key mismatch** (its RSA key changed
  versus the one in `known_hosts`). I did not bypass that check.

**A physical power cycle of `amdsrv` is required.** The repository's
`tools/emergency_reboot.sh` needs a root shell on the machine and explicitly
says agents must not run it; it is also written for a host that still answers.

## Expected state after it returns

- The 470 driver should reload cleanly. The blocked channel was in a userspace
  Vulkan submission; it does not persist across a reboot.
- The GRUB cmdline from this session persists:
  `radeon.cik_support=0 radeon.si_support=0 amdgpu.cik_support=1 amdgpu.si_support=1`,
  so the AMD iGPU will come back on `amdgpu` with RADV Vulkan 1.3 and Rusticl
  OpenCL 3.0.
- Docker containers carry `unless-stopped`/`always` policies, so they should
  return on their own. `ollama`, `netdata` and the pm* services are systemd
  units and will restart normally.
- **Do not use the proprietary NVIDIA Vulkan path on this card.** A
  capability gate can prevent the known timeline-semaphore submit, but it
  cannot make the driver's already-observed close-path deadlock safe. Keep
  ZONOS3 on the Kaveri/RADV path. See
  `INCIDENT-amdsrv-2026-12-09-nvidia-deadlock.md` and
  `KEPLER_VULKAN_ROOTCAUSE.md`.

## Prevention

- Any probe against a closed driver must use only **fenced, time-bounded**
  waits and must not create work whose prerequisites can never be met.
  `vkQueueWaitIdle` and `vkDeviceWaitIdle` are unbounded and are not safe on
  a driver that can mis-handle a wait. A fence timeout bounds the wait; it
  does not cancel the submission or unblock the queue.
- The probe suite now lives in `/tmp/opencode/kepler-470/` with this caveat
  recorded; `semtest.c` section C is disabled by default and must not be
  enabled on the production host.
- The general lesson for the driver project: a closed driver's Vulkan
  implementation can wedge the whole machine, and the same applies to the
  clean-room driver's own wait paths. Wait handling needs to be bounded and
  timeout-based by construction.
