# RTD3 policy values and VRAM threshold (PR #1023 review, F3/F4)

Original driver: 580.178.04 `nv-kernel.o_binary`, SHA-256 prefix `5269a23ffba19a17`. Evidence tags: `[A]` static
disassembly (objdump; the REA bridge did not start in this session), `[S]` the 580.178.04 `kernel-open` sources
(compiled into the stock module), `[N]` open-gpu-kernel-modules 580.95.05, used only to name things. Nothing here was
observed on hardware. `nvp` is the RM private state; offsets are into it.

## Scope: what this driver does with it
Stock's rules below are evidence. This driver follows them only in part; `docs/STOCK_DIVERGENCES.md` SD-83 has the full
list of differences. In short: the default mode arms nothing unless `rtd3_enable=1`, and an armed GPU suspends only
while no client, kernel open or exported dma-buf holds it.

After use: the parked runtime worker holds no runtime-PM reference (`nv_rs_runtime_park_wait`, `gpu_owner.c`), so the
last close starts the autosuspend delay. The suspend stops the worker, and the resume starts it again (GSP-RM boots
again, and the client heap is zeroed again). A GV100 that was opened stays in D0: its parked worker holds the operation
lock the suspend needs. No suspend of this mechanism was run on hardware for this change.

## Default mode (`rm_init_dynamic_power_management`, 0xd74380) `[A]`: the rule matches, the default does not

- regkey 3 (default): chip = `(pmc_boot_42 >> 20) & 0x3ff`; above 0x171 and (`nv_is_chassis_notebook` or
  `nv_acpi_is_battery_present`) gives FINE (2), otherwise NEVER (d743f6..d7441f, d74690..d746ef). The third input,
  `nv+0x289`, is the Tegra rail-gating flag and is always 0 here.
- Any mode is forced to NEVER without `nv_dynamic_power_available` or without `_PR3` (d74439..d74464).
- `nvp+0x238` keeps the regkey, `nvp+0x1f0` the mode; unknown values give NEVER plus a log line.
- `nv_allow_runtime_suspend` is called only for mode FINE chosen by regkey 3 (d74507, d74658..d7466a).

`rtd3_pm::rtd3_init_policy` computes the same mode, but `rtd3_arm_policy` decides what probe arms (SD-83):
- regkey 3 arms nothing unless `rtd3_enable=1`. `NV_RS_RTD3_DEFAULT_RULE` (`pci_driver.c`) is 0, so probe does not even
  read the inputs of stock's default rule.
- regkey 1 and 2 need `_PR3`, as stock, and both act as mode 1. `rtd3_enable=1` arms regkey 1 to 3 without `_PR3`.
- A GPU the driver never boots (diagnostic only) is never armed.

`nv_rs_battery_present` is stock's `nv_acpi_is_battery_present` `[S]` (`nv-acpi.c`): any ACPI device whose `_BIX`
element 4 or `_BIF` element 3 is 1 (rechargeable). Those are firmware methods. Stock calls it only for regkey 3, a chip
above 0x171 and no notebook chassis (d743ec, d74405, d74694, d746da); `nv_rs_rtd3_init` has the same condition behind
`NV_RS_RTD3_DEFAULT_RULE`, so with that at 0 it never runs.

## `_PR3` lookup `[S]`: matches

`nv_init_dynamic_power_management` (`nv-pci.c`) evaluates `_PR3` on the GPU itself under a hypervisor and on the
upstream bridge (`pci_dev->bus->self`) otherwise; `nv_acpi_power_resource_method_present` needs a package whose first
element is a power resource or a local reference. `nv_rs_rtd3_init` / `nv_rs_acpi_pr3_present` do the same, but
only for regkey 1 and 2 without `rtd3_enable=1`; the other modes do not use the answer.

## Video memory threshold: partly matches

- Storage `[A]`: `NVreg_DynamicPowerManagementVideoMemoryThreshold` in MiB, capped at 0x400, stored in bytes at
  `nvp+0x230` (d74483..d7449f, d745b0). Default 200 `[S]` (`nv-reg.h`). Same here.
- Use, GPU with live clients `[A]`: `_nv000722rm` (`RmCanEnterGcxUnderGpuLock` `[N]`), 0xd73755..d737a0: without GC6
  support (`pGpu+0x94e`) or without a configured upstream port (`nvp+0x258`), the GPU may go idle only if the used FB
  query succeeds, `used <= nvp+0x230` (`cmp %rax,0x230(%rbx); jb` to "return false") and the GCOFF-disallow refcount
  `nvp+0x22c` is 0. Otherwise the GPU stays in D0 and is checked again later. With GC6, VRAM self-refreshes instead.
- `_nv000768rm` (GCx entry `[N]`), 0xd7514c..d7515b, repeats the compare and also refuses GCOFF for a threshold of 0.
- GCOFF copies the used VRAM to system memory before power-off (FBSR `[N]`).

This driver has neither GC6 nor the VRAM copy, and it suspends only with no client open. Result
(`PmState::vram_keeps_d0`): above the threshold the GPU stays in D0, as stock without GC6. At or below it stock would
copy and power off; this driver stays in D0 as well, because powering off would lose the contents. VRAM can be in use
with no client, for example through a dma-buf export. So the threshold value itself does not change the outcome until
the VRAM copy exists. With no VRAM in use the GPU suspends.

## Idle delay: deliberate difference

- Last close `[N]` (`os_unref_dynamic_power`, deferred idle already torn down): stock calls `nv_indicate_idle` at once.
  `nv_indicate_idle` uses `pm_runtime_put_noidle` without autosuspend `[S]`.
- Idle with live clients `[A]`: checks are scheduled 5 s apart (`$0x12a05f200` ns at d731e2 and d732b5), then 200 ms
  (`$0xbebc200` ns at d73876) before idle is indicated.
- The 500 ms autosuspend in `nv.c` is in `nv_pci_tegra_pm_init`, Tegra only `[S]`.

This driver uses the autosuspend delay `rtd3_delay_ms` (default 500 ms) in every mode, counted from the last use or the
last refused suspend. It is a debounce, not a stock value, and keeps the GPU in D0 that much longer after the last
close. A suspend refused before the teardown (busy lock, VRAM in use, lease held) is retried on the same delay, where
stock re-checks every 5 s. With `rtd3_delay_ms=0`, or after a teardown that failed, there is no such retry: the next try
needs a new idle event.

## Fine and coarse

Stock FINE can power down with idle clients; COARSE only when no client holds the GPU. This driver treats both as
coarse (a client always keeps D0) and reports `Enabled (coarse-grained)` for both. The difference keeps the GPU in D0
longer and never suspends where stock would not.

## Removing a GPU that KMS still has open: waits as stock
Stock, from the shipped 580.178.04 module source `[S]`:
- `nv_pci_remove` (`nvidia/nv-pci.c`) calls `nvidia_modeset_remove(gpu_id)`, then waits, 500 ms at a time and without
  a limit, until `usage_count` is 0. External GPUs skip the wait. `nv_pci_shutdown` calls the modeset remove and does
  not wait.
- `nv_drm_remove` (`nvidia-drm/nvidia-drm-drv.c`) unplugs the DRM device and then frees its KMS device
  (`nvKms->freeDevice`), also while user space still has the DRM node open. So the wait normally ends at once.
- `nvidia_dev_get` / `nvidia_dev_put` (`nvidia/nv.c`) know a GPU only by its `gpu_id`.

This driver does the same: `nv_rs_rmapi_modeset_remove_gpu` (`rmapi_node.c`) unregisters the GPU, so it takes no new
open, and waits, 500 ms at a time and without a limit, until its modeset opens are closed. The DRM remove path frees the
KMS device (`nv_rs_drm_detach_kms`), also while user space still has the DRM node open. One difference: the removal
frees the devices of open `/dev/nvidia-modeset` files itself (`nv_rs_modeset_revoke_gpu_devices`), where stock waits for
those clients. So no open of a removed GPU is left when another GPU can be bound at its address.

The retained DSC cleanups and unquiesced session masks of that `gpu_id` are dropped at the removal. They describe work
on hardware that is gone, and the next GPU at the same address must not run them.

### States of a GPU and of its modeset opens
| state | owner | registry place | close debt | RM device instance |
|---|---|---|---|---|
| live, no open | RM API node (`rmapi_node.c`), until remove | live entry (32, one per minor) | none | none, unless a user file attached the GPU |
| live, opened | the KMS device, one open each | live entry with a count; it reserves a retired record | none | the one RM gave at attach, fixed while any open remains |
| being removed | the removal, until the last open and the last close in progress are done | live entry marked `removing`; an open gets -ENODEV | none | unchanged until the RM API node goes |
| registered again with another attachment, without a removal (retired; no known path does this) | the KMS devices still open | retired record (64), next to the new live entry | the open count; each close takes one off | that of the new attachment |
| GPU at the id of a retired record | RM API node | its own live entry | an open gets -EBUSY until the old count is 0 | none until its first open |
| new GPU while all 64 records are used or reserved | RM API node | live entry: it registers | its first open gets -ENOSPC; the RM open is undone | none |
| removed while a runtime start still runs | the removal | the start can register the GPU again; the removal stops the worker and then drops that entry too | none | none |
| registration refused (a driver bug: more live GPUs than minors) | RM API node, compute only | none, error in the log | none | not affected |
| refused open (-ENODEV, -EBUSY, -ENOSPC, RM open error) | nobody | unchanged | none added | none kept |
| failed open (no session, or no Core under GSP-RM) | the opener, under `nv_rs_kms_open_lock`; never on a device list | the count goes back in the same teardown as a last close | none left | released with the RM open |
| client of a failed open or a close that RM does not free | retained session; the next open of the GPU retries it | not a registry matter | none: the GPU open is closed anyway | none |

At most one of the two counts of a `gpu_id`, live or retired, is not zero, so a close needs no more than the id. The
record is reserved by the first open, so a new registration never fails and never drops a count. A GPU has at
most 8 retained sessions; then its opens get -EBUSY until RM frees one or its firmware is confirmed stopped. One is
enough for that while its DSC, FEC or power-off cleanup is not finished.

## Device instance of a GPU: matches `[A]`
`nv-modeset-kernel.o_binary` of 580.178.04, SHA-256 prefix `9a8640a8f49c88cf`, opened in REA; the instructions were
read with objdump, because the pseudo-code garbles relocated constants. Addresses are `.text` offsets.

- kapi AllocateDevice `_nv000013kms` (0xd2cd0): `nvkms_open_gpu(gpuId)` (d2d18), then root client control `0x205`
  (`GPU_GET_ID_INFO_V2`) with the GPU id (d2e01). `deviceInstance` at +0x08 of the reply goes to `dev+0x1c` (d2e52,
  d2e65). It is the `deviceId` of class `0x80` (d2eaf) and of the NVKMS ALLOC_DEVICE request (+0x20, d2fcc).
  Any failure tears everything down and calls `nvkms_close_gpu` (d2dc4): stock publishes no device either.
- NVKMS open device `_nv003166kms` (0x62d30): for each attached GPU it compares `deviceInstance` (+8) of control
  `0x202` with the requested device id (62f24), opens the GPU that matches (62f3a) and allocates class `0x80` with that id (62fb6).

So the number is RM's, given at attach. The modeset module asks RM for it with control `0x205`
(`kms_open_for_rm_device`), as stock does; the difference that stays is SD-242 in `docs/STOCK_DIVERGENCES.md`.

### Number of a GPU in the NVKMS state tables `[S]`
The owner, permission and setting tables are indexed by a number the modeset module gives a GPU
(`nv_rs_kms_table_indexes`), not by the instance above. It is this driver's own: stock keeps that state in its device
object. Reasoned from the source and tested in `tests/vm/test_modeset_dp_dsc.py`; not run on hardware.

| state | owner | number |
|---|---|---|
| never opened since this module was loaded | nobody | none; given at the first open, which clears what the tables hold for it |
| open, or closed and still present | the GPU | stays the same, with the settings |
| removed, a call in progress still has the device | that device | kept; the next GPU gets another one |
| removed, no device left | nobody | free; cleared when it is given out again |
| all 32 numbers taken | - | a GPU without one gets -ENOSPC, and the open is undone |

Every ALLOC_DEVICE handle has a device behind it, and so a number: without one the call fails.
