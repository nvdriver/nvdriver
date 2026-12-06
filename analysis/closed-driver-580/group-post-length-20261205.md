# Group post is 0x14 bytes, not the 0x434 buffer: the runtime 0x56 lead

Date: 2026-12-05. Offline REA; GPU1 still `dead0007`/unbound after W7.

## The stock wire form

The GPU0 oracle ring entry for a group post carries the message length in
the four bytes before the request:

```
... 14000000 001300001b00000000000000000000001b000000000000000000000000000000 ...
    ^ 0x14     ^ request
```

The request is 20 bytes:

```
00 13 00 00 1b 00 00 00 00 00 00 00 00 00 00 00 1b 00 00 00
```

- unit `0x13` at `[1]`, function `0` at `[2]`, status preset `0x1b` at `[4]`
- class at `[0x10]`; no inline group data
- the group itself is read by the PMU from its surface

The first-open table gives the same 0x14 request size for the four Perf
groups, with surfaces `0x1d1130`, `0x1c0200`, `0x1a23b0`, `0x15a2a0`.

## Our deviation

`Step::Group` used `Group::request` as the PMU message length. Those values
(0x434, 0x124, 0x1f4, ...) are the driver's buffer/read-back sizes, not the
wire length: the test heap formula `(request + 0x17) & !3` and the captured
posted form with 0x431 zero bytes both say buffer. We sent 0x434-byte
messages where stock sends 0x14.

At INIT the PMU accepted the oversized posts; the runtime re-post of the
first group, Perf class `0x1c`, returned `0x56` in W5/W6. The wire length is
the one concrete difference between our post and the stock runtime post.

## Fix

`gv100_pmu_stock.rs`:

```rust
pub const GROUP_POST_BYTES: usize = 0x14;
...
Step::Group(index) => {
    let g = GROUPS.get(index)?;
    let len = GROUP_POST_BYTES;
    ...
    out[0x10] = g.class;
}
```

The seed upload in `stock_vf_prepare` already populates the group surfaces,
so the 0x14 post reads the same data the stock driver leaves there. The
`Group::request` values remain for buffer/heap sizing.

Module `af79de6c`; tests 1673/0; kernel module gate PASS (largest stack
1016).

## W8 window

Cold PSU boot, then NDIV=74:

```sh
v100_pmu_seed=1 v100_pmu_vfe_enable=0 v100_vfe_invalidate=0
v100_vf_ndiv=74 v100_p0_gpc_ndiv=74 v100_p0_gpc_max_ndiv=204
v100_vf_period=1 v100_vf_settle=1 ...
```

Check: INIT `564f0300..` accepted; runtime `564f0400..` (now 0x14 posts)
`0`; `f0`; `e9`/`ea`/`eb`/`e2x`/`e23`/`e24`; no `f1`, no `e1`, no
`dead0007`. If the group passes but PERF 2 still returns 0x56, the Perf Load
(bit 29) is the next gate; do not replay the full sequence again.
