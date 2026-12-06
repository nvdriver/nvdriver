# Volta super-surface / SSMD layout from the stock trace

Date: 2026-12-05 late window. Source: `reports/vfio-region-0000_03_00_0-stock.trace`,
the W15/W16/W17 probes, and the nvgpu `super_surface_priv.h` layout.

## What the stock trace shows

The stock host clears the super surface at `region3+0x8000..` with 8-byte zero
writes (289 writes at 0x8000..0x8018 and 2,953 at 0x8200..), then reads the
header at `region3+0x8214..0x8220`:

```
0x8214 = 0x00010602   hdr.data.address.lo
0x8218 = 0x00000103   hdr.data.address.hi   -> data buffer 0x10310602
0x821c = 0x00000000   hdr.member_mask
0x8220 = 0x000000c0   hdr.dmem_buffer_size_max (0xc0)
```

The header sits at offset `0x214` of the surface. That matches the nvgpu
`struct super_surface` order with the Volta twist seen in W17:

```
0x000..0x200   32 ssmd descriptors (W17 late read: ids 0, small sizes)
0x200..0x214   fbq cmd/msg queues
0x214..0x224   struct super_surface_hdr
```

The stock host's group writes at `region3+0x4ba60` are the surface base
`0x8000` plus the literal `0x43a60`; the InfoROM block is `0x8000+0x3ba60`.
The stock table's descriptor values read at `region0+0x810080` earlier
(`0xab543a60`, `0xaba3ba60`, `0xabf3ba60`) carry the low 20 bits
`0x43a60`/`0x3ba60` and a `0xab...` tag; that is the SSMD entry tag, not a
plain offset. `0x810080` itself is the PMU DMEM window (`0x18ee6ab9` status),
not the table.

## Why W17 found nothing

W17 read the **control** surface at offset 0 and found the fbq fields
(`0x20a00/0x1b`, `4/1`) — the descriptors at 0..0x200 are present but their
`id` fields are zero and the `size` values are small (`0x1b`, `1`), i.e. the
PMU has not published the member table the way the stock dump shows. W18's
scan for `size == 0x410` over the first 0x1000 is therefore not guaranteed to
match: the unit-0x0c member may carry a different `size` field, while its
`offset` is the stock `0x43a60`.

## W19 probe (next build, morning window)

1. Log the header at surface offset `0x214` (address lo/hi, member mask, dmem
   max) as notes `535600d0..d3`.
2. Log **all 32** descriptors' `id/offset/size` for the first 32 slots, not
   only the `0x410` matches, and log any descriptor whose `offset == 0x43a60`
   or `size == 0x410` separately.
3. Keep the unit-0x0c client upload at `0x43a60` until the table confirms a
   different offset; the 0x56 is a state/table refusal, not a transport halt.
4. Do **not** run a first open tonight: every first open so far set
   `dead0007` on unload and the next recovery is the morning PSU cycle.

## nvgpu member IDs (web/GitHub check, 2026-12-06)

`include/nvgpu/pmu/super_surface.h` (OE4T `patches-rel-36`):

```
0x00 THERM_DEVICE     0x01 THERM_CHANNEL   0x03 VFE_VAR
0x04 VFE_EQU          0x0B VOLT_DEVICE     0x0C VOLT_RAIL
0x0D VOLT_POLICY      0x12 CLK_DOMAIN      0x13 CLK_PROG
0x15 CLK_VIN          0x16 CLK_FLL         0x17 CLK_VF_POINT
0x18 CLK_FREQ_CTRL    0x19 CLK_FREQ_DOMAIN 0x1E CHANGE_SEQ
0x20 PSTATE           COUNT 0x21
```

The unit-0x0c group (`_nv059935rm`, surface `0x43a60`) is **VOLT_RAIL_GRP
(0x0C)**; its SET descriptor id is `0x0C | 0x10000 = 0x1000C`. The table has
**33** descriptors (0x21 × 16 = 0x210), then the fbq, then the header at
`0x214` — W17 scanned only 32 slots and missed the 33rd at `0x200`. W19b
(module `0da08b1d`) logs all 33 (`0x200..0x262`).

Upstream check: #543 and #353 have no comments after 2026-12-05T10:22 /
07:38; master 2026-12-06 adds VBIOS P0/boost PROM parsing (#631/#636) and
unrelated UVM/DRM work; the GeekFreaks fork has no commit after
2026-12-05T09:11. No new SSMD/unit-0x0c answer upstream.

## Status

- GPU1/GPU0 stock, route active, `sm70-guard` PASS, ECC 0/0, no `dead0007`;
  W18 module `9f37c4b5` built but not run.
- Overnight telemetry automation `aut_24858f599001kI5BOmqN9vg57R` every 10
  minutes, expires 08:00Z.
