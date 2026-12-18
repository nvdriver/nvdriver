# Divergences from stock behaviour

Every place where nvdriver knowingly does something other than stock NVIDIA (580.178.04, or 620.73.04 for the 620
ABI) is listed here, with the stock reference, nvdriver's reason, and the symptom that should lead back to it. Stock
often does a thing for a reason nobody wrote down: when a bug looks unexplained, check this list for the area first.

Rules (AGENTS.md §1.4):
- A divergence is any behaviour that differs from stock on purpose: a shortcut, a simplification, a different
  mechanism, a missing step. Unknown or accidental differences are bugs, not entries.
- Each entry has an ID (`SD-<n>`, never reused). The code site says `stock divergence SD-<n>` in its comment, so
  `rg 'SD-<n>\b'` finds both ends.
- When a divergence is removed, mark the entry **Closed** with the commit instead of deleting it.
- "Stock's likely reason" is a guess unless it cites a source; label it so.

Format: **Stock** (with source), **nvdriver**, **Why**, **Stock's likely reason**, **Suspect it when**, **Code**,
**Status**.

Entries arrive with the change that introduces the divergence, filed under a section for its area (Memory and BAR1,
Display, GSP, ...). IDs are handed out once and keep their number even when another change lands first, so the list
may have gaps. SD-1 to SD-25 are taken by changes under review (SD-24 and SD-25 by the memory-ordering change);
a new entry starts at SD-26.

---

## Display

### SD-15: SET_FLIPLOCK_GROUP is refused
- **Stock:** 580 `SetFlipLockGroup` (`nvkms.c:4753-4840`) validates the request (devices, disps, active heads, modeset ownership) and `nvSetFlipLockGroup` enables hardware fliplock across the requested heads.
- **nvdriver:** returns `-EINVAL` for every request, with a one-time warning. Stock's own failures are also `-EINVAL`, so only a valid request differs.
- **Why:** nothing in `nvidia_rs_modeset` drives fliplock yet. 620 changed the layout (328 -> 72 bytes), so 620 clients are refused before the handler.
- **Stock's likely reason:** guess: fliplock keeps multi-head flips from tearing across CRTCs that share a swap group.
- **Suspect it when:** a multi-head or framelock client (nvidia-settings, a VR compositor) fails to lock flips; dmesg shows "SET_FLIPLOCK_GROUP ... refused".
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`nv_rs_modeset_set_fliplock_group`).
- **Status:** open.

### SD-26: vblank-sem surfaces are imported at ENABLE, not REGISTER_SURFACE
- **Stock:** `REGISTER_SURFACE` with `useFd` imports the RM object into the modeset client at register time (`nvkms-surface.c:506-526`). `EnableVblankSemControl` then lazily CPU-maps that already-imported surface (`nvkms-vblank-sem-control.c:266-277`).
- **nvdriver:** `REGISTER_SURFACE` retains the export fd. `ENABLE_VBLANK_SEM_CONTROL` imports that fd with `0x3d06` through a temporary fd, then CPU-maps the imported memory.
- **Why:** this tree's `REGISTER_SURFACE` keeps a dma-buf or RM export fd for later scanout import; it does not yet create the stock per-plane RM handle at register time.
- **Stock's likely reason:** guess: importing at register time lets later NVKMS commands use the surface without another fd import, and matches the RM handle lifetime of the registered surface.
- **Suspect it when:** `ENABLE_VBLANK_SEM_CONTROL` fails at "map" / "vblank sem surface import (0x3d06)" even though `REGISTER_SURFACE` succeeded, or a surface registered without a retained RM export fd cannot be enabled.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_vblank_sem_map`).
- **Status:** open.

## DRM

### SD-14: SEMSURF_EXPORT_TO_SYNCOBJ_POINT frees its chain node on failure
- **Stock:** 620 `nv_drm_semsurf_export_to_syncobj_point_ioctl` (`nvidia-drm-fence.c:1883-1910`) allocates the `dma_fence_chain` before creating the semsurf fence and jumps to `done` without freeing it when that create fails.
- **nvdriver:** frees the chain with `dma_fence_chain_free`. Statuses and their order are unchanged.
- **Why:** a leak on a user-triggerable error path.
- **Stock's likely reason:** guess: oversight.
- **Suspect it when:** never expected to matter; listed for completeness.
- **Code:** `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_ioctl_semsurf_export_to_syncobj_point`).
- **Status:** open.

### SD-27: CPU-only FENCE_WAIT writes post_wait_value without waiting for pre_wait_value
- **Stock:** 620 `__nv_drm_semsurf_wait_fence_work_cb` (`nvidia-drm-fence.c:1575-1597`) registers an RM waiter `{waitValue = pre, newValue = post}` through `nvKmsKapiRegisterSemaphoreSurfaceCallback` (`nvkms-kapi-sync.c:408-439`). RM writes `newValue` only after the semaphore has reached `waitValue`.
- **nvdriver:** an RM-backed surface does the same (`REGISTER_WAITER` with `pCallback = NULL`). A CPU-only surface (`rm_client == 0`) writes `post_wait_value` immediately and ignores `pre_wait_value`.
- **Why:** a CPU-only surface has no GPU writer that could overwrite a later value; the DRM fence context path is RM-backed.
- **Stock's likely reason:** guess: every DRM semaphore surface is an RM object, so stock has no CPU-only path.
- **Suspect it when:** a host fixture or a surface created without RM handles sees `post_wait_value` before `pre_wait_value`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_semsurf_signal`).
- **Status:** open.
