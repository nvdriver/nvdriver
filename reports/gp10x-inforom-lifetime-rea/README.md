# Pascal InfoROM mount lifetime

This record derives the lifetime rule that nvdriver's Pascal InfoROM slot follows. Evidence tags
keep stock static analysis [D] separate from nvdriver source reading and inference [I]. No
hardware run is part of this record.

## Stock rule [D]

In NVIDIA 580.178.04, `OBJINFOROM` is the GPU child at `GPU+0x22e0`, class `0xe1639`.
`_nv037356rm` (`PreInitLocked`, `0x068e2bd0`) first checks its mount pointer at `+0x660`.
An existing pointer returns success without locating or rebuilding the filesystem. On a new
mount, the method stores the successfully constructed filesystem pointer and clears it, after
calling teardown methods `+0x48` and `+0x50`, if either subsequent initialization step fails.
`_nv037357rm` (`PreUnload`, `0x068e2d50`) does not clear `+0x660`; ordinary unload/load keeps
the mount. `_nv037342rm` (`StateDestroy`, `0x068e31e0`) calls the filesystem destroy/teardown
methods and clears `+0x660`. These methods establish retry on a new `PreInitLocked` after a
failed mount, persistence across ordinary unload/load, and retirement at object destruction.

Stock class and child-list evidence applies this shared rule to GP100, GP102, GP104, GP106,
GP107 and GP108. P100 (`10de:15f8`) uses a distinct acquisition scan in nvdriver, but the shared
slot ownership/publication lifetime is the same; this does not establish scan or control
answer parity with a stock mounted filesystem. Stock SPI flag/device construction failures
are deliberately outside this change.

## nvdriver lifetime and synchronization [D/I]

`activate_legacy_runtime` in `src/nvidia/kernel/rmapi_node.rs` is called by the legacy worker
in `adapter_start.rs`. The worker holds `nv_rs_rm_api_lock`; activation takes the separate
RMAPI node lock (`nv_rs_rmapi_lock` in `kernel-open/nvidia/rmapi_node.c`) while updating GPU
facts and mounting or republishing the slot. The order is API lock then node lock. RM control
dispatch holds the node lock while borrowing `GpuFacts.gp100_inforom`; removal uses this same
lock to remove facts. The mount therefore cannot be cleared or changed while a control reader
borrows it.

`nv_rs_rmapi_node_gpu_remove` in `kernel-open/nvidia/rmapi_node.c` removes facts under the node
lock, unlocks to drain outstanding work and stop/join the runtime owner, then reacquires the
node lock to call `nv_rs_rmapi_gpu_inforom_remove`. This places slot release after both reader
unpublication and activation-worker quiescence. Keeping the slot keyed by GPU id until then
also prevents a different id from acquiring its bytes. Normal runtime stop/resume is not
removal and keeps the successful slot. A failed first read leaves no published reference and
returns a newly claimed slot so a later activation can retry.

The PBL retired-page step runs after the mount operation and may fail. Activation drops the
node lock before calling `deactivate_runtime`; this failure path leaves the mounted slot
published/cached. This matches the evidence that stock `PostLoad` failure does not itself
destroy the child, but the stock methods traced here establish persistence only on condition that the
object survives generic state-manager rollback.

## Reach and validation limits

The Rust branch is the shared `arch == 0x130` path, covering GP10x and the existing P100
magic scan. It does not widen support to GV100, Maxwell, NVGI nonzero-base images or another
family. The GP106 hardware comparison posted on the pull request (#1771) is from commit `2f8aaaaca`,
before this lifetime change; no P100 hardware run of this lifetime change exists. The lifetime change is supported
here by stock static evidence and host/offline tests, not by a new physical-card run.
