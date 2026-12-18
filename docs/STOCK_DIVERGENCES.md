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

### SD-1: BAR1 is a fixed 1:1 window plus an on-demand arena
- **Stock:** CPU-RM builds its own BAR1 VA space and maps every CPU mapping on demand, reusing mappings
  (`kbusInitBar1_GM107`, `kbusMapFbAperture_GM107`); 64 KiB pages when BAR1 <= 256 MiB
  (`kbusDetermineBar1Force64KBMapping`). Nothing is mapped permanently except RM's own needs.
- **nvdriver (GSP GPUs, `Ga10xMem::bar1_identity`):** BAR1 below `client_base` + 2 MiB maps VRAM 1:1 for good
  (page-table pool, probe page); only the rest (about 146 MiB of 256 on TU104) is an on-demand arena of 64 KiB pages.
- **Why:** the page-table pool is written by the CPU through BAR1 and needs a fixed mapping; the arena was added on
  top of the earlier all-identity window (nvd-j8t.28).
- **Stock's likely reason:** with on-demand mapping all of BAR1 is shared by whoever maps now; no fixed carve-out
  wastes it, and any VRAM offset is mappable.
- **Suspect it when:** a CPU map fails with -12 / `NV_ERR_NO_MEMORY`, or a dma-buf importer's map or mmap fails
  with -ENOSPC (arena full); P2P through BAR1 or `nv_rs_modeset_vram_alloc(BAR1-mappable)` fails for memory above
  about 110 MiB (they only use the static window); `BAR1: static map past the window refused` in dmesg. dma-buf
  exports map pieces the window covers 1:1 and the rest through the arena at map time (`dmabuf_bar1_place`).
- **Code:** `src/nvidia/kernel/ga10x_mem.rs` (`bar1_identity`, `bar1_dyn_*`), `src/nvidia/src/mmu/bar1_dynamic.rs`
  (`init_window`), `rmapi_memory.rs` (`gsp_bar1_static_check`), `rmapi_node.rs` (`dmabuf_bar1_place`).
- **Status:** open.

### SD-2: an arena unmap that is not confirmed retires the range
- **Stock:** (GV100 path in this tree) keeps such ranges as `pending_unmap_ops` and retries.
- **nvdriver:** the VA range is left out of the free list for good and an error is noted.
- **Why:** a stale BAR1 TLB entry may still name the range; never handing it out again is the safe minimum.
- **Suspect it when:** `BAR1 arena: unmap not confirmed, range retired` appears; the arena slowly shrinks.
- **Code:** `src/nvidia/kernel/ga10x_mem.rs` (`bar1_dyn_unmap`).
- **Status:** open.

