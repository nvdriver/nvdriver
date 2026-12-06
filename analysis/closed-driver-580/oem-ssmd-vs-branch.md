# OEM SSMD vs the branch seed model (key insight)

Date: 2026-12-05. Source: `OE4T/linux-nvgpu` `patches-rel-36`,
`drivers/gpu/nvgpu/common/pmu/super_surface/super_surface.c`,
`super_surface_priv.h`, and `common/pmu/boardobj/boardobjgrp.c`.

## The OEM protocol

`struct super_surface` (`super_surface_priv.h`) begins with **32
`super_surface_member_descriptor` entries**, 16 bytes each:

```
u32 id;      // low 16 bits member, BIT(16)=SET, BIT(17)=GET_STATUS
u32 offset;  // byte offset of the member within the super surface
u32 size;    // byte size
u32 rsvd;
```

The table is 512 bytes at super-surface offset 0. `nvgpu_pmu_ss_create_ssmd_lookup_table`
(`super_surface.c`) reads the 32 descriptors after the PMU init message and
splits them into `ssmd_set[id]` / `ssmd_get_status[id]`.
`nvgpu_pmu_get_ss_member_set_offset()` returns `ssmd_set[member_id].offset`.

The boardobj group path (`boardobjgrp.c`, `pmu_cmd_send_rpc`) writes the
constructed group buffer with:

```
nvgpu_mem_wr_n(... pmu->super_surface, pcmd->super_surface_offset,
              pcmd->buf, ...);
```

and then sends the `0x14` SET RPC. The group bytes are **not inline** in the
RPC and are **not** validated by the V/F seed header rule; the offset comes
from the PMU-populated SSMD table.

## Why W10-W13 failed

- W10: the unit-`0x0c` SET at stock offset `0x43a60` halted the PMU at PC
  `0x530`. The stock offset is the stock PMU RTOS's SSMD assignment, and the
  group bytes were not present/valid in our independent layout.
- W11/W12: the Perf range and Pmgr fn4 were accepted, but PERF 2 still
  halted at PC `0x7dd4`. The missing state is the unit-`0x0c` client object,
  not the Perf/Pmgr tables.
- W13: forcing the unit-`0x0c` buffer through `Seed::parse`/`GROUPS` is a
  category error. The V/F parser expects a `[type, 0xff/rev, class, 0]`
  header at the group surface; the stock unit-`0x0c` buffer is class-specific
  boardobj data (the dense 0x410 bytes), so the parser rejects it. The
  `0x43a60`/`0x3ba60` dense buffers are not V/F groups.

## Correct next build

1. **Read the SSMD table**: after the PMU init message, read the 32
   descriptors at super-surface offset 0 (the `nvdriver` surface base
   `0x8000`; descriptors at `0x8000 + idx*16`).
2. **Member identity**: the unit-`0x0c` client's SET member is the descriptor
   used by the OEM `boardobjgrp_pmu_cmd` for that group. Match the member
   id/offset against the stock capture; the stock descriptor for the group
   has offset `0x43a60` and size `0x410`.
3. **Upload the raw buffer**: write the captured 0x410-byte class-specific
   buffer (the dense stock data) at **our** `ssmd_set[member].offset`.
4. **Send the SET**: the `0x14` unit-`0x0c` function 0 request, then the
   InfoROM/I2C commands, Perf range, Pmgr fn4, class-0x19, PERF 2, and the
   runtime invalidate.
5. If the SSMD member cannot be identified reliably, the fallback is an
   **inline `0x434` SET** carrying the raw group buffer (the V/F groups prove
   the generic handler accepts the inline form), which bypasses SSMD.

The branch needs a small SSMD table reader and a raw client buffer; the V/F
`Seed`/`GROUPS` parser stays for the 22 V/F groups only.

## State

- GPU1 is unbound after W13, **no `dead0007`**; GPU0 stock; the route is
  stopped. A cold PSU cycle restores GPU1/stock and is the clean state for
  the next window.
- The W13 seed/GROUPS experiment is evidence, not the next build; the SSMD
  reader + raw buffer is.

## Evidence

- `super_surface.c`, `super_surface_priv.h`, `boardobjgrp.c`
  (`/home/master/analysis/nvgpu/`)
- `analysis/closed-driver-580/w10-20261205.md` … `w13-20261205.md`
- `reports/vfio-region-0000_03_00_0-stock.trace`
- `/home/master/.cache/driver-qa/w13-20261205-200602.log`
