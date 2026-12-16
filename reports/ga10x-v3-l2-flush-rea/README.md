# GH100+ (MMU v3) sysmem L2 flush: static evidence

Category: [A] static analysis only. Derived by `objdump -dr -j .text` of the stock 580.178.04
`nv-kernel.o_binary` (stripped `_nvNNNNNrm` names), not a Ghidra decompile. No oracle and no
Hopper/Blackwell hardware were available; the result is not validated on silicon.

- Control 0x410116 SURFACE_FLUSH_GPU_CACHE = `_nv043658rm` @0x56460; it calls kmemsys vfunc +0x120
  (pGpu,pKmem,pMemDesc,aperture,op); op 1=INVALIDATE 2=WRITEBACK 3=EVICT; aperture 1=SYSTEM 2=VIDEO.
- KernelMemorySystem HAL init `_nv005925rm` stores slot 0x120/0x128: `_nv041575rm`/`_nv041588rm`
  (Volta..Ada, the v2 path) or `_nv041574rm` @0x4c5900 / `_nv041587rm` @0x4c5660 (v3). Chip index
  decoded by `_nv006052rm` @0xbf2230: GH100=0x3c, GB10x=0x3d..0x42, GB20x=0x45..0x4b select the v3 pair
  (group1 mask 0xf0000000, group2 mask 0xfe6); AD10x (0x34..0x3b) does not.
- `_nv041574rm`, SYSTEM aperture: INVALIDATE and EVICT = H(0x10f810) then H(0xf10); WRITEBACK = H(0x10f810).
- Poller H = `_nv041587rm` (read only): ticket = rd(issue); issue/status = 0xf10/0xf14, 0xf18/0xf1c
  (base `*(pGpu+0x416c)` = 0xb80000, same field `_nv041674rm` uses for +0xf00), 0x10f808/0x10f80c,
  0x10f810/0x10f814. Loop: st = rd(status); bit31 clear -> done; ((first31 - st31) & 0x7fffffff) > 0x8c
  -> done; timeout 0x65 -> error.
- Pre-flush: stock first calls kbus vfunc +0x398 (`kbusSendSysmembarSingle`), which depends on the chip ([S] open source
  580.178.04, `g_kern_bus_nvoc.c:1357-1373`, `kern_bus_gh100.c:2909`). #1707 added both forms to the driver
  (`SysmembarFlush::for_boot`), and the evict uses them (`Ga10xGpu::fb_flush`):
  - GH100, GB100, GB102: `_nv039551rm`, GSP control 0x20800a70 (`INTERNAL_BUS_FLUSH_WITH_SYSMEMBAR`).
  - GB10B, GB110, GB112, GB202, GB203, GB205, GB206, GB207, GB20B, GB20C: `_nv039550rm`
    (`kbusSendSysmembarSingle_GH100`), which polls the ticket pair 0x10f800/0x10f804
    (`NV_XAL_EP_UFLUSH_FB_FLUSH` / `_COMPLETED`) with the 0x8c distance rule above.
- CPU writes to video memory (zeroed pages, page tables) need no sysmembar in stock: `kbusFlushSingle_GV100`, which is
  the HAL of every discrete chip up to GB20x ([S] `g_kern_bus_nvoc.c:1347-1355`, `kern_bus_gv100.c:381`), only reads back.
  `Ga10xMem::flush_vram_writes` does that alone where the sysmembar is a GSP control, and adds the BAR0 flush elsewhere.
- Implemented: `flush_l2_sysmem_gh100` in `src/nvidia/src/gpu/ga10x_gsp.rs` (EVICT case only).
