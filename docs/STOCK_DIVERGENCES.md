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

## Memory and BAR1

### SD-3: KMS memory gets BAR1 on first CPU use and keeps it until free
- **Stock:** nvidia-drm maps dumb buffers up front at creation (`nv_drm_dumb_create`: "Always map dumb buffer
  memory up front", `nvidia-drm-gem-nvkms-memory.c:491-498`); other NVKMS memory is CPU-mapped through `mapMemory`
  when a mapping is requested and unmapped with it.
- **nvdriver:** `kms_alloc_memory` and imports take no BAR1. `kms_map_bar1` (ops `map_bar1`) maps on the first drm
  mmap, vmap or prime fence context, and the mapping stays until the memory is freed.
- **Why:** scanout reads VRAM through the ContextDma and needs no BAR1; mapping everything up front used up the
  arena with the greeter's buffers.
- **Stock's likely reason (guess):** an up-front dumb-buffer map turns mmap failure into creation failure, which
  userspace handles better than a failing mmap.
- **Suspect it when:** an mmap/vmap of a DRM buffer fails with -ENOMEM (`kms_map_bar1: ... no BAR1 mapping`);
  arena use grows with buffers that were once CPU-mapped.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_map_bar1`), `kernel-open/nvidia-drm/nvidia_rs_drm.c`
  (`nv_rs_kms_mem_bar1`).
- **Status:** open (unmap with the last CPU mapping: nvd-j8t.29).

### SD-6: block-linear KMS memory carries a kind hint
- **Stock:** `nvKmsKapiAllocateVideoMemory` (`nvkms-kapi.c:761-837`) sends no PTE kind; RM picks it from the attr bits.
- **nvdriver:** passes `caps.generic_page_kind` for block-linear allocations.
- **Why:** kept from before the request was aligned with stock; not re-derived.
- **Suspect it when:** block-linear or compressed surfaces show corruption or fail to allocate.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_alloc_memory`, `req_pte_kind`).
- **Status:** open, to be checked against REA.

## Display

### SD-9: OR pixel depth follows the surface at modeset time
- **Stock:** derives the output depth from the dpy colour attributes (`nvkms-modeset.c:1570`, `:2986`), independent of the framebuffer format.
- **nvdriver:** uses the surface depth at modeset; a later format-only flip keeps it.
- **Suspect it when:** colour banding or wrong depth after switching between 8- and 10-bit surfaces.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (commit path, "OR depth stays what the last modeset chose").
- **Status:** open.

### SD-23: a sysmem DRM framebuffer gets a ContextDma attempt instead of no NVKMS surface
- **Stock:** `nv_drm_framebuffer_init` (`nvidia-drm-fb.c:167,236`, 620.85.02) creates no NVKMS surface
  (`pSurface = NULL`) when a plane's memory is not vidmem and the device has video memory. ADDFB2 still
  succeeds; the plane check (`nvidia-drm-crtc.c:1241`, cursor `:317`) returns -EINVAL on commit.
- **nvdriver:** ADDFB2 calls `prepare_scanout`, which tries an NV01_CONTEXT_DMA over the sysmem and binds it.
  For fd-imported, non-contiguous sysmem the alloc fails, the memory is marked `no_scanout`, and the plane
  check returns -EINVAL. The user-visible result matches stock. Our own forced-sysmem fbdev fallback
  buffers rely on the same path to scan out when they are DMA-contiguous; stock would refuse them.
- **Why:** the fbdev console fallback (fbdev=1 without vidmem) needs sysmem scanout.
- **Stock's likely reason (guess):** a pre-C9 ContextDma is base plus limit, so display cannot reach
  non-contiguous sysmem; stock does not try.
- **Suspect it when:** dmesg shows `no sysmem pages`, `sysmem ContextDma alloc/bind failed; not scannable`
  or `fb N memory cannot be scanned out` for a client that rendered without a modifier (e.g. `kmscube -A` without
  `-m`; NVIDIA GBM places linear surfaces in PCI memory, stock as well). That client also fails on stock.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_prepare_scanout`),
  `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_plane_atomic_check`).
- **Status:** open.
