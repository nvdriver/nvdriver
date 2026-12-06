# Live late VOLT/CLK capture (2026-12-04, read-only BAR3)

## Method

`tools/bar3_poll.py` mapped BAR3 + `0x8000` read-only on `0000:03:00.0` and scanned
the 16 HPQ and 16 LPQ elements for 25 s while a short CUDA load ran on GPU1.
The stock 580.178.04 driver stayed bound; no module was loaded, no queue or
register was written, and the route was not stopped. 109 relevant requests
were captured. The raw JSON stays in `/home/master/analysis/`; this page
contains only the decoded layout.

## SET and sanity payload (`unit 0x0e`, func 2 / func 5)

Both use the same `0xd8` request:

| offset | value |
|---|---|
| `+0x00` | `00 0e 02 00` (SET) or `00 0e 05 00` (sanity) |
| `+0x10` | client `1` |
| `+0x14` | `1` |
| `+0x18` | rail `0` |
| `+0x1c` | target uV |
| `+0x20` | floor uV |
| `+0x24..+0x2f` | 12 zero bytes |
| `+0x18 + 0x18*n`, n=1..7 | `u32 0xffffffff` + 28 zero bytes |

The `+0x04` and `+0x0c` fields in a captured queue element are transport
command-memory fields; the builder does not set them.

Live SET/sanity pairs observed (target / floor uV):

- 725 000 / 693 750
- 700 000 / 693 750
- 706 250 / 693 750
- 712 500 / 693 750

The func-5 sanity request immediately precedes the SET and carries the same
target and floor. These are calibration points around the boot rail, not the
1380 MHz loaded point.

## CLK `0x0b`

| offset | value |
|---|---|
| `+0x00` | `00 0d 0b 00` |
| `+0x10` | 4 (entry count) |
| `+0x14..+0x43` | four 12-byte entries: `{u32 domain, u32 frequency_khz, u8 0 + 3 pad}` |
| `+0xa4` | `1` |
| `+0xa8` | `0` (rail) |
| `+0xac` | target uV |
| `+0xb0` | floor uV |
| `+0xb4..+0xd7` | zero |

Domains observed: `1`, `2`, `4`, `0x00100000`. Frequencies ranged from
1 050 000 to 1 237 000 kHz. The `+0xa4..+0xb3` tail always matched the
associated SET's target and floor, so it is semantic, not stale stack data.

## Implication

The current SET and sanity builders leave `+0x20` zero and entries 1-7 zero,
and `init_clk_0b_rpc` leaves the `+0xa4..+0xb3` tail zero. The live capture
shows stock sends the floor and seven `0xffffffff` sentinels in both VOLT
requests, and the rail target/floor in the CLK tail. Wire this shape before
the next hardware SET.
