# nouveau invariants (MIT, cross-check only)

Upstream nouveau is MIT-licensed; rules below are used only as hypotheses to
confirm against the stock 580.178.04 binary (`nv-kernel.o_binary`, disassembly
cache `/tmp/opencode/nvk-dasm.txt`) and live traces. None of these are proven
stock behaviour until marked VERIFIED in RESULTS.md.

- **WPR region placement** — `drivers/gpu/drm/nouveau/nvkm/subdev/acr/gm200.c:169`
  → first-fit from 256 KiB, 256 KiB aligned, `NVKM_MEM_TARGET_INST`.
  Status: cross-check only; our `maxwell_wpr::region_for` now matches
  (`FIRST_FIT = 0x40000`), stock binary unverified.
- **WPR image write path** —
  `drivers/gpu/drm/nouveau/nvkm/subdev/acr/base.c:299`
  (`nvkm_kmap`/`nvkm_wobj`) → BAR aperture, not PRAMIN.
  Status: hypothesis; ours changed to `bar1_bringup::write_vram`.
- **WPR verification** —
  `drivers/gpu/drm/nouveau/nvkm/subdev/acr/gm200.c` `gm200_acr_wpr_check`
  (`acr/base.c:105`) → compare start/limit registers, no VRAM byte compare
  outside debug. Status: hypothesis; ours now `wpr1_bounds` (0x10cd4 idx 2).
- **PBDMA enable** —
  `drivers/gpu/drm/nouveau/nvkm/engine/fifo/gk104.c`
  `gk104_fifo_init_pbdmas`: `nvkm_wr32(0x000204, mask)` then
  `nvkm_mask(0x002a04, 0xbfffffff, 0xbfffffff)`.
  Status: hypothesis; our 0x2a04 reads 0x800003ff (row 12 of RESULTS.md).
- **PBDMA register blocks** —
  `gk104.c` `gk104_runq_intr_1` uses `0x04014c/0x040148/0x040120 + p*0x2000`
  → 3 PBDMAs on this GM204, PFIFO aperture ends at 0x46000.
  Status: VERIFIED empirically (run 4 notes).
- **CCSR channel control** —
  `gk104.c` `gk104_chan_start`: `nvkm_mask(0x800004 + id*8, 0x400, 0x400)`;
  `gk104_chan_bind`: `nvkm_mask(0x800004 + id*8, 0x000f0000, runl->id << 16)`
  then `nvkm_wr32(0x800000 + id*8, 0x80000000 | inst>>12)`.
  Status: enable matches; stock `_nv040207rm` disassembly confirms OR 0x400
  (row 10/11).
- **Engine status** — `gk104_engn_status` reads `0x002640 + 8*id`.
  Status: VERIFIED (run 6 read 0x2640 = 0x90080000, chid 8 internal).
