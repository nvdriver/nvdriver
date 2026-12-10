# NVKMS IDLE_BASE_CHANNEL (cmd 14) evidence

Target: stock 580.178.04 `nvidia-modeset` (`target/stock-580-kmods/nvidia-modeset/nv-modeset-kernel.o_binary`,
sha256 `9a8640a8f49c88cfcc0773d728d6b2a28b877794c95ec63a5e950b2d8385a83d`). Source cross-check: NVIDIA/open-gpu-kernel-modules
tag `580.178.04` (an oracle for values, not copied code). Categories: `[D]` static decompile of the closed binary,
`[S]` open-gpu source at the same tag. Nothing here was run on hardware.

## Wire layout [D]
- ioctl table `_nv002458kms` (rodata 0x11d7e0, 72-byte entries); entry 14: paramSize `0x24`, copy-in `0x14` at +0, copy-out `0x10` at +0x14; handler `.text+0x1cb0`.
- Handler reads `deviceHandle` at +0 and `subDevicesPerHead[head]` at +4+4*head (head 0..3), zeroes 16 bytes at +0x14 on every pass and ORs `1<<sd` into `+0x14+4*head` for each head still busy. There is no disp handle and no mask range check.
- [S] `nvkms.c` `IdleBaseChannel`/`IdleBaseChannelAll`/`IdleBaseChannelCheckIdle` (lines 2438-2545): same flow; `nvkms.c` `IdleBaseChannel`: unknown device handle or a caller below `nvKmsOpenDevHasSubOwnerPermissionOrBetter` returns FALSE; `nvidia-modeset-linux.c:1515` maps FALSE to `-EPERM`.

## Timeout and result [D][S]
- Poll loop: 2,000,000 us (`0x1e8480`) with `nvkms_yield()`; `0xbebc200` (200 s) when pDevEvo field `0x272` is neither 0 nor 7 (simulation platform in `nvExceedsTimeoutUSec`). After the timeout the function returns TRUE with the last pass's reply.
- The `IdleBaseChannelAll` doc comment says non-idle heads are forced idle; neither the code [S] nor the callees `_nv003069kms` (RM channel-state query per hw head) / `_nv003044kms` (headSurface flip queue, `nvHsIdleFlipQueue(force=FALSE)`) [D] stop anything. Busy heads are only reported.
- Heads that are not active (`nvApiHeadIsActive`: empty `activeDpys`) and subdevice bits not requested are skipped [S][D].

## "Busy" definition [S][D]
- `nvIdleMainLayerChannelCheckIdleOneApiHead` (`nvkms-flip.c:1023`): for each hw head of the api head, `IsChannelMethodPending` on the main-layer channel; an RM failure counts as not pending.
- `nvEvoIsChannelMethodPendingC3` (`nvkms-evo3.c:7028`) = `!nvEvoIsChannelIdleC3`, whose state comes from RM `NVC370_CTRL_CMD_GET_CHANNEL_INFO` on `NVC372_DISPLAY_SW`.
- Deviation here: no RM display control object is allocated yet, so the window channel's `PUT` (+0x000) vs `GET` (+0x004) is compared instead. Offsets: `NVC37E_PUT 0x0`/`NVC37E_GET 0x4` (`clc37e.h:50,52`), `NVC57E` and `NVC67E` identically (`clc57e.h:49,51`, `clc67e.h:49,51`) [S], and this module's own `nvdisp_pb_wait_idle()` polls GET at +4. `PUT == GET` means every submitted method was consumed, which is not the same as the RM `IDLE` state; an all-ones read (device gone) is treated as busy here while stock treats an RM failure as idle.
- The window base `0x10000 + head*0x1000` is the one `kms_hw_commit_head` already uses for the same channels; it is not re-derived here.

## Not established
- RM `GET_CHANNEL_INFO` vs `PUT == GET` equivalence on silicon (needs a capture of both while a flip is in flight).
- Privileged and sub-owner permission levels are not modeled by this driver; only the modeset owner passes.

## Guest VM capture (emulated device, no host GPU)
`NV_RS_VMLINUZ=target/vm/vmlinuz python3 tools/vm/run_desktop_drm_guest.py` (QEMU/KVM guest, project modules built from this
tree, `nvidia_rs_modeset.ko` after the owner-gate commit) passed all checks including `modeset_ioctl` (stage 41), clean unload, no
oops. Stage 41 now requires cmd 14 to return 0, each reply word at +20 to be 0 or 1 over a 0xaa sentinel, and all-zero on the
virtual device. This exercises the wire layout, owner gate and no-hardware path in a real kernel. It does not exercise a busy
channel, and it cannot compare RM `GET_CHANNEL_INFO` with `PUT`/`GET` (the emulated device has no display RM).

## Physical-GPU capture (RTX 4070 Laptop, VFIO guest, rust driver) [T-replacement]

`tools/vm/window_chan_sampler.c` maps BAR0 and prints `<CLOCK_MONOTONIC ns> win put get` for windows 0..3 (`BAR0+0x690000+win*0x1000`, +0 PUT, +4 GET) on every change. Run in the guest beside `desktop_drm_smoke`.

- Windows 1..3 stayed 0/0. Window 0 showed two short transients, each about 0.3 ms: PUT=0x50 GET=0x4c -> 0x50, and PUT=0xa0 GET=0x84 -> 0xa0.
- This fits "PUT != GET only while work is in flight, then equal", the assumption `kms_head_base_idle` makes. It does not prove RM `GET_CHANNEL_INFO` state == IDLE is the same condition; RM channel state could not be observed.
- Limit: the guest read no EDID (`connected=0 edid_valid=0 edid_size=0`), so the smoke stops at stage 15 and no full modeset ran. The transients come from the stages before it.
- Not done: the same sampling against a stock modeset client.
