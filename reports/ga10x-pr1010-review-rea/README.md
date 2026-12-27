# PR #1010 reviewer findings: REA evidence against 580.178.04

Binary: `nv-kernel.o_binary` 580.178.04, sha256 `5269a23ffba19a17...` (`target/stock-580-kmods/nvidia/`).
Tags: [A] static analysis of the 580.178.04 binary (objdump/REA); [S] open-gpu-kernel-modules 580.95.05 source, used
only as a guide to name what the binary does.

## F7: `GspSystemInfo.clPdbProperties` IO_COHERENT bit

- [A] `_nv019483rm` (0x7fa00) is `clSyncWithGsp`: it is called once, from `_nv054780rm+0x224`, with
  `rdi = OBJSYS(_nv029075rm)->+0x208` (OBJCL) and `rsi = r15+0x20` (GspSystemInfo). It tests 38 OBJCL property bytes
  in order and sets bits 0..37 of `pGSI+0x70` one by one (`setne`/`or $imm`/`bts $n`), then copies
  `+0xb4 -> +0x78`, `+0xa8 -> +0x8a` (FHBBusInfo), `+0xd8 -> +0x94` (chipsetIDInfo).
- [A] bit 32 (`cmpb $0x0,0x6a(%rdi); bts $0x20,%rax`) is OBJCL byte `0x6a`.
- [S] chipset.c `clSyncWithGsp_IMPL` lists 38 `CL_SYNC_PDB` entries; the 33rd (index 32) is
  `PDB_PROP_CL_IS_CHIPSET_IO_COHERENT`. Bit 0 is `PDB_PROP_CL_PCIE_CONFIG_ACCESSIBLE` (byte `0x48`).
- [A] `_nv019439rm` (0x7ed90) is `clConstruct_IMPL`: `EnteredRecoverySinceErrorsLastChecked(+0x80)=0`,
  `pPcieConfigSpaceBase(+0xc0)=NULL`, `movb $0x1,0x6a(%rdi)` -> IO_COHERENT is TRUE by construction.
- [S] the only FALSE setter is `Nvidia_T210_setupFunc` (chipset_info.c:940, Tegra SoC). [A] the other
  `movb $0x0,0x6a(...)` in the binary (`_nv037440rm+0xe2`) writes `OBJSYS+0x210`, not OBJCL (`+0x208`).
- Result: nvdriver's `(1 << 0) | (1 << 32)` at `GspSystemInfo+0x70` matches stock on an x86 PCIe host. Match.
- Not covered: the other 36 bits depend on the chipset table (`chipset_info.c` setup functions, ASPM/ASLM/LTR
  properties); nvdriver leaves them 0, as before this PR.

## F5: L2 cache-op poll timeout units

- [A] `_nv041574rm` (v3 `kmemsysCacheOp`, 0x4c5900) zeroes a 24-byte timeout at `rbp+0x8`, calls kbus vfunc
  `+0x398` (pre-flush), then `_nv059509rm(pGpu+0x1e08, &timeout, 0, 0)` once and passes the same `&timeout` (`r9`)
  to every poller call (`call *0x128(%r14)` = `_nv041587rm`).
- [A] `_nv041587rm` (0x4c5660) loop: read status; done if bit 31 clear or the 31-bit distance > `0x8c`; then
  `cmp $0x65,%r13d; je error` where `r13d` is the return of the previous iteration's
  `_nv059505rm(pGpu+0x1e08, pTimeout, 0xcf)`; between reads `_nv049819rm` (spin/yield). On `0x65` it logs via
  `_nv047869rm` with the iteration count (`rbp+0x14`).
- [S] `0x65` is `NV_ERR_TIMEOUT`; `_nv059509rm`/`_nv059505rm` are `timeoutSet`/`gpuCheckTimeout`
  (gpu_timeout.c); `timeoutSet(pTD, &t, 0 = GPU_TIMEOUT_DEFAULT, 0)` arms `pTD->defaultus`, which
  `osGetTimeoutParams` (arch/nvalloc/unix/src/os.c) sets to 4 s in graphics mode, 30 s in compute mode, flag
  `GPU_TIMEOUT_FLAGS_OSTIMER`.
- Result: stock's limit is wall-clock time (one deadline for the whole cache op), not a read count. Fixed:
  `flush_l2_sysmem_tu102`/`flush_l2_sysmem_gh100` take an `expired()` check; `Ga10xMem::evict_l2_sysmem` builds it
  from one `now_ns()` deadline of `L2_CACHE_OP_TIMEOUT_US` = 4 s (graphics-mode default) and pauses 1 us between
  reads. Compute mode (30 s) is not modelled.

## F2: invalidate form of the UVM TLB flush on GA10x

> The nvdriver code described in the sections from here on is this PR's before it was merged with master `65d95ceac`.
> The stock facts ([A], [S]) stay valid. `rm_downgrade_membar` and `flush_for_uvm` no longer exist: every GSP GPU sets
> both membar bits for RM and UVM, on purpose (SD-24 in `docs/STOCK_DIVERGENCES.md`), so "wrong" below only means
> "not what 580.178.04 RM does". The L2 evict at unmap is decided per mapping or VA space and skipped on Turing (SD-25).

- Callers of `rmapi_node::flush_gpu_tlb{,_checked,_completed}` (the UVM entry point that reaches
  `gsp_route::ga10x_flush`/`ga10x_flush_all` on GSP GPUs): `uvm_node.rs` unmaps (semaphore pool, sked reflected,
  external ranges), page-tree teardown and `uvm_interface_ffi.rs` page-directory switches (old root retired).
  These are PTE downgrades in RM terms (`gvaspaceInvalidateTlb(..., PTE_DOWNGRADE)` on unmap/root change).
- [A] Stock RM, PTE downgrade: `_nv040843rm` (`kgmmuInvalidateTlb_GM107`) calls HAL slot `+0x178`
  (`kgmmuSetTlbInvalidateMembarWarParameters`). The HAL constructor `_nv005914rm` sets the slot to `_nv040948rm`
  (bits 6 `SYS_MEMBAR` and 7 `ACK_GLOBALLY`, returns 0) only for chip mask `0x3e0`, TU102..TU117. GA100, GA10x, AD10x
  and later get `_nv040944rm` (`xor eax,eax; ret`). The open source agrees (`g_kern_gmmu_nvoc.c:577-585`). So the word
  is `0x80000001` for one PDB and `0x80000003` for all, with `0xc0` added on Turing only.
- [A] Stock UVM never writes this register. It pushes a method (`uvm_hal_ampere_host_tlb_invalidate_all`) with
  `ACK_GLOBALLY` for any membar, and `SYSMEMBAR` enabled for a SYS membar, which `uvm_hal_downgrade_membar_type` picks
  except for local video memory.
- Result: RM downgrades (`flush_and_invalidate(_, true)`, `flush_for_release`) write stock RM's word per chip
  (`rm_downgrade_membar`). An earlier version of this PR set both bits for them on every chip, which was wrong from
  GA100 on. Master set them on no chip, which is wrong on Turing.
- UVM flushes (`ga10x_flush`, `ga10x_flush_for_release`, `ga10x_flush_all`: `flush_for_uvm`) write `0x800000c3` on every
  chip. This word is derived from the method above, not from a register write of stock, and has not run on hardware.
  The callers pass no aperture, so `SYS_MEMBAR` is also set for local video memory and for map-only callers.

## F9: SYS_COH / SYS_NONCOH choice for client sysmem mappings

- [A] `_nv026096rm` (0x44da20 region; `dmaAllocMapping`, named in analysis/closed-driver-580) resolves
  `pLocals->cpuCacheSnoop` (`+0x50`) from `pMemDesc+0x84`: `1` (DISABLE) -> 0 (`0x44e2c8`), `2` (ENABLE) -> 1
  (`0x44dce0`), `0` (DEFER_TO_MAP) -> `(flags >> 4) & 1` (`0x44dc70`, NVOS46 `CACHE_SNOOP`), else `0x40`
  (`NV_ERR_INVALID_STATE`). `gpuCacheSnoop` (`+0x54`) comes from `pMemDesc+0x80` the same way.
- [A] sysmem aperture (`+0x74`): P2P set -> error; `memdescGetFlag(pAdjustedMemDesc, 0x800000000)`
  (`MEMDESC_FLAGS_ALLOC_SKED_REFLECTED`) -> 3 (`SYS_NONCOH`, `0x44f2be`); else if
  `pMemoryManager+0x42f` (`bPlatformFullyCoherent`) -> `3 + (gpuCacheSnoop != 0)` (`0x44f601`); else
  `3 + (cpuCacheSnoop != 0)` (`0x44fadb`): 4 = `SYS_COH`, 3 = `SYS_NONCOH`.
- [S] `memdescSetCpuCacheSnoop` is called only in `kernel_fifo_gh100.c`; a sysmem memdesc is zero-initialised, so
  `cpuCacheSnoop` is `DEFER_TO_MAP` and the NVOS46 flag decides.
- nvdriver (`resolve_sysmem_coherent` + `map_dma_ga10x`): flag set -> `SYS_COH` (match); flag clear on an
  uncached/WC allocation whose kernel mapping is UC -> `SYS_NONCOH` (match). Divergence, safe direction: flag clear
  on a CPU-cached allocation, on pages whose kernel mapping is not UC, on every mapping made while any DMA map is
  bounced (`nv_rs_rmapi_os_pages_cpu_uncached`), and on shared/RUSD pages -> `SYS_COH`, where stock picks `SYS_NONCOH`.
  Stock's no-snoop choice relies on the client having asked for it; nvdriver keeps snooping where a no-snoop read could
  see stale CPU-cache data. A swiotlb bounce buffer is write-back memory, so the choice is made for each batch of pages
  after its DMA map exists; a page keeps its DMA address, so batches already written stay right. SKED-reflected
  sysmem is refused before this point (`map_direct`). Pinned user pages (OS descriptors)
  are always mapped `SYS_COH`.
- Against master: master writes `SYS_COH` for every client mapping. This PR adds `SYS_NONCOH` only in the case above
  where stock picks it too, so no value that is new here differs from stock; the remaining `SYS_COH` cases are master's
  value. `SYS_NONCOH` there would be unsafe with this driver's CPU mappings: the GPU then reads memory without
  snooping, and memory whose CPU mapping is write-back (a CPU-cached allocation, an uncached one whose kernel alias is not
  UC, or a bounce buffer) can have its newest data only in the CPU cache.

## F8: RC journal record layout in `rpc_rc_triggered` and log volume

- [S] `_kgspRpcRCTriggered` (kernel_gsp.c 580.95.05) walks `rcJournalBuffer` in steps of
  `rcdbGetOcaRecordSizeWithHeader(RmRcDiagReport)` = `ALIGN_UP(sizeof(RmRcDiag_RECORD) + sizeof(RmRCCommonJournal_RECORD), 8)`;
  `RmRCCommonJournal_RECORD` is 40 B (Header 4, GPUTag 4, CPUTag 8, timeStamp 8, stateMask 8, pNext 8), `RmRcDiag_RECORD`
  is `idx u16 @0, timeStamp u32 @4, type u16 @8, flags u32 @12, count u16 @16, owner u32 @20, processId u32 @24,
  data[200] {offset, tag, value, attribute} @28` = 3228 B -> stride 3272.
- [A] `_nv053827rm` (`rcdbAddRcDiagRec`): stores `idx` as u16 at `+0`, rejects `count` (u16 `+0x10`) above `0xc8`
  (200), writes the timestamp at `+4`, and adds the record with size `0xc9c` (3228).
- [A] `_nv053849rm` (RC diag ring lookup): record `i` at `base + (i % n) * 0xcc8` (3272), reading `idx` u16 at
  `+0x28` (40 + 0), `flags` at `+0x34` (40 + 12), `owner` at `+0x3c` (40 + 20), `processId` at `+0x40` (40 + 24).
- Result: nvdriver's decode (common 40 B, type `+8`, flags `+12`, count `+16`, entries from `+28`, stride 3272) matches.
- [S] stock prints the entries only in DEBUG builds (`NV_PRINTF(LEVEL_INFO)` under `#if defined(DEBUG)`) and otherwise
  stores them (`rcdbAddRcDiagRecFromGsp`). Fixed: the per-record and per-entry lines (up to 4 x 201 per RC event) now
  go through `nv_rs_ga10x_error_ratelimited` (`dev_err_ratelimited`); the one-line RC summary is kept.
- The journal is decoded for the 580 firmware only (event header 0x2c bytes, same in 595.45.04). The header of
  615.71.09 is 0x3c bytes and that of 620.85.02 is 0x40, with other fields at those offsets, so nothing is decoded there.

## Round 2, F1 and F4: L2 eviction of GPU-cached (`VOL = 0`) system memory at map and at unmap
Tags: [A] objdump of `nv-kernel.o_binary` 580.178.04, [S] open source of the same version.

| HAL slot (`_nv005925rm`) | selected for | function | result |
|---|---|---|---|
| `+0x1f0` `kmemsysNeedInvalidateGpuCacheOnMap` | Maxwell, Pascal, GV100, Turing (mask word 0 `0xff000000`, word 1 `0x3ef`, chip indexes from `_nv006052rm`: `0x18` GM107 to `0x29` TU117; decided at `0xbc7e9c`, `0xbc8ab0`) | `_nv041642rm` (`0x4c5280`) | `!vol && aperture in {PEER, NONCOH, COH}` |
| same | GA100 and later | `_nv041641rm` (`0xbc7750`) | 0 |
| `+0x1f8` `kmemsysNeedInvalidateGpuCacheOnUnmap` | Turing and earlier | `.text+0xbc8e50` | 0 |
| same | GA100, GA10x, AD, GH, GB (word 1 `0xf9f8fc00`, word 2 `0xfe6`) | `_nv041644rm` (`0x4c6500`, source name `_T194`) | `!vol && (PEER \|\| NONCOH \|\| (COH && !bPlatformFullyCoherent))` |

- [S] `virt_mem_allocator_gm107.c:2428`: the map side evicts before the PTE write. `:1482-1487`, `:1717`: the unmap
  side does `kmemsysCacheOp(FB_CACHE_SYSTEM_MEMORY, FB_CACHE_INVALIDATE)` after the PTE clear and TLB invalidate.
- [S] `nv_gpu_ops.c:4286-4294`: for UVM's external PTEs RM evicts at map and returns `bNeedL2InvalidateAtUnmap`
  from the unmap HAL; stock UVM then invalidates L2 itself at unmap (`uvm_map_external.c:1280`).
- nvdriver before: evicted at map only, in two of the five places that install such PTEs, and the UVM bridge returned
  `bNeedL2InvalidateAtUnmap = 0`. On GA10x the needed half (unmap) was missing.
- nvdriver now: every place that installs a `VOL = 0` system-memory PTE on a GSP GPU goes through
  `Ga10xGpu::prepare_cached_sysmem_map`; every downgrade invalidate then evicts L2 after the TLB invalidate
  (not when the FB flush before it failed: the call has failed then), and its
  failure is a failed unmap (pages kept). The bridge returns the stock flag.
- Differences from stock: the map-side evict also runs on GA100 and later; the unmap-side evict
  is decided per GPU (any such PTE since boot), not per mapping, and also runs on Turing; after an L2 operation
  timed out, the next ones wait 10 ms for L2 instead of 4 s until one ends without a timeout. The FB flush before it has its own limit
  (100 ms) and neither counts against the L2 limit nor marks L2 as stuck.
- Round 3 added the fourth UVM site: the FECS event buffer, which `mmu_v2::channel_resource_pte` maps `VOL = 0`. Which
  `VOL` stock UVM picks for that buffer was not derived. The `VOL = 0` itself is master's (`channel_resource_pte` is not
  changed by this PR); the evict is what that PTE needs.
- Round 3, not stock-derived: a failed FB flush no longer skips the TLB invalidate (`Ga10xGpu::flush_and_invalidate`).
- Not covered here: the native (pre-GSP) RM path does not evict at map, although stock's mask includes Maxwell, Pascal
  and GV100.
- Not run on hardware. Exercised by the kernel-unit register fixture (`ga10x_mem::tests`, `ga10x_objects::tests`).

## UVM managed ranges: what this PR changes for them

Managed ranges themselves are as on master (`66414447a`): a range whose flush failed keeps its host pages
(`pending_free`) until a later flush of its trees succeeds. Two paths there do not wait for that: the failed-mmap path of
`managed_map_cpu_gpu` frees its pages before it flushes, and `managed_unmap_gpu` drops the flush result. Both are master's
and not changed here. The PTEs of managed ranges are `VOL = 1`, so no L2 line can hold their data.

Every call in `uvm_node.rs` that reaches changed code and can affect a managed range. The first four rows are GSP GPUs only:

| call | before (master) | after (this PR) | on failure before / after |
|---|---|---|---|
| `flush_gpu_tlb`, `flush_gpu_tlb_trylock` in `free_managed_range_slot`, the drain, the mmap flush, the failed-mmap flush, `managed_unmap_gpu`, prefetch | FB flush, invalidate in upgrade form | FB flush, invalidate in downgrade form, L2 evict if GPU-cached sysmem was ever mapped | `free_managed_range_slot` and the drain keep the pages and retry; the mmap flush sets `TLB_FLUSH_PENDING`; the others as above / the same. A failed L2 evict counts as a failure too, so pages are kept **more often**. The downgrade form also waits for the GPU's outstanding writes |
| the same calls, time under the locks on a stuck GPU | up to 300 ms | plus, once GPU-cached sysmem was mapped, 10 to 100 ms for the FB flush before the L2 evict and 4 s for the first stuck evict, then 10 ms each | longer wait, **worse** for latency only |
| `flush_gpu_tlb_completed` in a 2 MiB split during an eager mmap, a prefetch or a migrate | fails if the FB flush or the invalidate timed out | also fails if the L2 evict timed out | mmap fails with `NO_MEMORY`, its pages are freed before the flush / the same. Fails **more often**; the pages were mapped only inside that mmap. Prefetch and migrate return `NO_MEMORY` and free no page |
| `flush_tlb_checked`, `ensure_tlb_clean` (external maps and unmaps mark the tree; prefetch, migrate and `set_page_directory` check the mark) | fails if the FB flush or the invalidate timed out | also fails if the L2 evict timed out | eager mmap refused (`BUSY_RETRY`) and faults of that tree cancelled, prefetch, migrate and page-directory registration refused, until a checked flush completes / the same. Happens **more often**; no page is freed |
| `unmap_channel_resource`, on **every** GPU, native ones included | no flush | a checked flush (`flush_tlb_for_release`) | none / the tree is marked (`tlb_rollback_pending`), with the effects of the row above. New on native GPUs as well; no page is freed by UVM |

## Context buffers: when their memory is freed

- `[S]` Stock `uvm_va_range_destroy_channel` (`nvidia-uvm/uvm_va_range.c:529-541`) clears the PTEs of a channel's buffers
  with a membar for a downgrade. `unmap_channel_resource` now invalidates too; a failure closes the tree to new
  mappings, as for an external unmap.
- On a GSP GPU RM invalidates the TLB for every space (`retire_ctx_maps`), then frees the buffers. It keeps them when the
  invalidate fails. On master it did not invalidate for buffers that UVM mapped.
- The sparse allocation and the media context now report a failed invalidate instead of dropping it. A failed sparse
  allocation takes its entries back and drops the object only when that was flushed and invalidated (#1707). The media
  context is reasoned only: no test runs it with a stuck register.
- A stuck FB flush costs 100 ms and a stuck invalidate 200 ms of busy-waiting under the node lock. Callers that free no
  page when it fails use `flush_for_release`: the release of a channel, a channel group, a space or a kernel channel, the
  retry of a quarantined space, and the UVM unmaps of a channel resource and a semaphore pool. After a timeout the next of them waits 10 ms per
  register (`STUCK_RETRY_US`, the rule L2 already had) until one completes. Not a stock limit. The invalidate is written
  only after the previous one finished, so the short wait can skip it; every other caller keeps the full limits, because
  some free their pages whatever the result. The unmap of a UVM external mapping keeps them too: after a failure
  its memory stays pinned and nothing tries the unmap again. The L2 evict is the exception for all of them: after one
  timed out the next waits 10 ms, so an external unmap whose evict then takes longer leaves its memory pinned for good. A
  full 4 s for each of up to 16384 unmaps would be worse, on a GPU whose L2 alone is stuck while the FB flush and the
  invalidate still complete. A GPU that answers nothing fails in the invalidate and never reaches the evict.
- A register that reads as a bus-loss or PRI-fault word does not count as idle in the FB flush and L2 waits: the wait
  fails, at once or at its limit, and the memory is kept. Stock only tests the busy bits, so this is stricter than stock.
  That includes the ticket pair `0x10f800`/`0x10f804` of #1707, whose wait took a fault word for a passed ticket.
- On GH100, GB100 and GB102 the FB flush is a GSP control (#1707). Its limit is that of every RPC (10 s), the 10 ms retry
  does not apply to it, and a release or an L2 evict on a GPU whose GSP no longer answers waits for it each time. The
  flushes before a TLB invalidate did so before this PR; the one before an L2 evict is new.
- The RM unmap of one mapping (`ga10x_unmap_root` and the pre-unmap of `NV_ESC_RM_UNMAP_MEMORY_DMA`) still pays the full
  limits for each call, as on master. New there is the L2 evict once GPU-cached system memory was mapped.
- The total for a GPU that never answers is still long. Calculated upper bounds at 20 ms each, not measured: 256 channel
  groups and 256 spaces about 10 s, 2048 channels with a Falcon context buffer about 41 s, and each UVM channel resource (up
  to 10 per channel) 20 ms. Each external mapping of a UVM file costs about 300 ms while the GPU stays bound, as on
  master: 100 mappings about 30 s, the maximum of 16384 about 82 minutes.

Buffers kept after a failure (`free_or_leak`) are a known limit. At most one Falcon buffer or three GR buffers stay per
failed release. They are in the kernel-side area, which is fixed at boot:

- The area comes back as a whole. `Ga10xMem::init` builds a new, zeroed page map at every GSP boot. After a failed
  teardown the old instance is kept in its quarantined slot (`retire_gpu`), and nothing allocates from it again.
- A full area is an allocation error: `alloc_inner` returns `None`, which the channel, GR and media allocations return
  as `NO_MEMORY` or `ENOMEM`. `int_used` only grows with pages marked in the map, so it cannot exceed the area. An FB flush that
  stays stuck makes every allocation fail before anything more can be kept.
