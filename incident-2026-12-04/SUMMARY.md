# minerva — 2026-12-04 GPU fault summary

Host: minerva, MSI MAG X870E TOMAHAWK MAX WIFI (MS-7E59), BIOS 5.A33, Ubuntu 26.10, kernel 7.3.0-11-generic
GPU: NVIDIA RTX 5050 (GB207, 10de:2d83), 0000:7a:00.0, VBIOS 98.07.1D.00.62, driver 620.73.04 (open, .run install)
Captured: 2026-12-04 16:36 CST

## Events

| time | event |
|---|---|
| 11:05–13:40 | 6 boots, 4 of them aborted 2–43 s in with no shutdown record |
| 13:46:35 | boot, runs 2 h 11 m |
| 15:49:33 | `SEC_FAULT _FSP_SCPM` + Xid 79 "GPU has fallen off the bus", NVKMS alloc failures, EDID read failures, `nvidia-modeset` wedged on semaphore held by kwin_wayland -> hard reset ~15:57:50 |
| 15:59:30 | boot, runs 27 m, idle |
| 16:26:39 | `SEC_FAULT _FSP_SCPM` again, **no** Xid 79, **no** EDID/display errors beforehand -> display lost, machine alive, hard reset |
| 16:31:45 | boot, dies at 16:31:46 (just after gpu-manager/basic.target) -> second reset |
| 16:34:28 | boot, current |

## Fault signature (identical both times)

```
NVRM: gpuHandleSecFault_GB202: SEC_FAULT lockdown detected. This is fatal. RM will now shut down.
NVRM: gpuHandleSecFault_GB202: SEC_FAULT type: _FSP_SCPM
NV_EP_PCFG_GPU_VSEC_DEBUG_SEC_1: 0x40000400
```
Context of the 16:26 fault: CPU 15, PID 0 (swapper) — i.e. reported from idle, not from a workload.
Last userland activity before it: routine `monarchy-issue-poll.service` at 16:26:26.

## Ruled out / retracted

- **HDMI cable**: not the cause. The 16:26 fault had no EDID or display-detect errors at all,
  whereas the 15:49 fault did. Those errors follow the fault, they do not precede it.
  A bad cable can still explain "screen dead, machine alive" on its own, but not `_FSP_SCPM`.
- **Idle power management / blanking**: display blank, dim, lock, suspend and GPU runtime PM are all disabled.
- **PCIe link width**: RTX 5050 is a native x8 card; `width.current=8` is correct. Gen1 at idle is
  normal link power management, not a fault.
- **Kernel oops / hung task**: neither watchdog fired today (`panic_on_oops=1`, `hung_task_panic=1`
  are set, but no oops and no D-state task occurred at 16:26). The display just died.

## Open hypotheses

1. GPU firmware / vBIOS fault (FSP secure monitor) — deterministic register value on both events
   argues for a specific trigger rather than random noise.
2. Board / power delivery marginality — supported by: 15 boots today with ~7 aborted during boot,
   the iGPU (`01:00.0`) disappearing from enumeration after 11:09, and earlier APU SMU boot failures.
3. Driver version specific (620.73.04 open kernel module, installed via .run, not distro packaging).

## Evidence files

- `boot-m3-kernel.log` — 13:46 boot incl. 15:49 fault (Xid 79, EDID errors, hung task)
- `boot-m2-kernel.log`, `boot-m2-full.log` — 15:59 boot incl. 16:26 fault
- `boot-m1-aborted.log` — the 16:31 boot that died after 1 s
- `boots.txt` — full boot list

## Not yet applied

- Auto-recovery watchdog (reboot on `SEC_FAULT`) — needs user approval, machine reboots.
- Clock pinning test (`nvidia-smi -lgc`), driver version A/B, BIOS/PSU checks.
