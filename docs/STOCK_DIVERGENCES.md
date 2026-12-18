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

### SD-16: no WINIM channels, and windows not owned before a head is used
- **Stock:** 580/620 `nvRMSetupEvoChannels` allocates every window immediate channel (C57B) next to each window
  channel, and `EvoInitWindowMappingC3` assigns windows to heads (`win >> 1`) at init.
- **nvdriver:** allocates window channels only, and gives a window an owner when its head is first modeset (in a
  core update of its own, before the interlocked modeset update; see the comment at the `!hs->hw_active` push).
- **Why:** nothing here uses immediate point-in updates; ownership at modeset was enough. Allocating WINIM and
  assigning owners early did not change the cursor failure that led here (dumps in nv620-spike/dispdump-winim,
  -owner).
- **Stock's likely reason (guess):** WINIM exists for cursor-like point updates that do not wait for a flip, and
  init-time ownership lets the first modeset interlock without a separate mapping update.
- **Suspect it when:** a window update fails INVALID_STATE right after a head is enabled, or a window point-in
  (cursor-like plane move) is needed.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_init_rm_display_session`, `kms_hw_commit_head`).
- **Status:** open.

### SD-17: colour pipeline: no dither, wider format bounds, no LUT notifier wait, NVKMS SET_LUT refused
- **Stock:** sets `HEAD_SET_DITHER_CONTROL` (0x221 on a TU104 8 bpc DP head) and core window format usage
  bounds 0x7. `nvEvoSetLut` waits for the LUT notifier before reusing one of a head's three LUT buffers, and the
  NVKMS `SET_LUT` ioctl programs client LUTs.
- **nvdriver:** the default LUT, the three LUT buffers per head and the DRM `DEGAMMA_LUT` / `CTM` / `GAMMA_LUT`
  properties follow stock per class (C37E: UNORM14 LUTs by ctxdma, no default LUT; C57E..C67E: FP16 ILUT / UNORM16
  OLUT by ctxdma; C97E+: the same by vidmem address). Dither is left at 0. Format bounds are 0xe (the packed RGB
  formats the primary plane advertises). The NVKMS `SET_LUT` ioctl still refuses real LUTs (`-ENODEV`); only DRM
  drives them. No notifier wait: one commit per vblank per head is assumed. Only the C57E path has run on
  hardware (TU104); C37E and C97E+ are built from stock's code and headers alone.
- **Why:** dither and bounds are cosmetic for 8 bpc RGB scanout; no NVKMS client sets LUTs yet.
- **Stock's likely reason (guess):** dither hides banding when the pipe is wider than the panel, and the LUT
  notifier is how stock knows a buffer is no longer scanned out.
- **Suspect it when:** banding on 8 bpc panels; a format outside 0xe refused by the window; a gamma change that
  tears or flashes during fast night-light transitions; on Volta or Blackwell, any `CMDre` at a LUT/CSC method
  (C37: 0x2b0..0x2ec window, 0x20a4..0x20ac head; C97: 0x688/0x68c window, 0x2158/0x215c head) or a cursor
  enable refused with `CMDre 0 200 1 5 43`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_set_head_color`, format usage bounds, `nv_rs_modeset_set_lut`).
- **Status:** open.
