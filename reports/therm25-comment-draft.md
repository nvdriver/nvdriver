@Cool3reeze — one more offline decode since the morning update: the THERM class-0x25 group (the trace's #24) now has byte-exact entry geometry. No hardware.

**Constructor.** `_nv059442rm` reads VBIOS table `0x12` through `dev->0x198` and stores the u32 at `obj+0x7730`; sets `obj+0xa0 = 0x14` (unit) and the class byte `0x25` at `container_of(obj)+3`; then registers two groups with `_nv017931rm`:

- primary `0x3c8c0`, `0x220` bytes, call args `(0x20, 0x10, 0x220, 0, 0x3c8c0)`
- copy-out `0x41d20`, `0x410` bytes, call args `(0x10, 0x20, 0x410, 0, 0x41d20)`

`_nv017931rm` writes only the 0x10-byte descriptor (`[+2]` slots, `[+4]` surface, `[+8]` size); the stored slot count is `0x20` for both.

**Entry maps.** The installed callbacks pin the layout:

- `+0x118` (`_nv016244rm`): `base + 0x20 + i*0x10`
- `+0x120` (`_nv016245rm`): `base + 0x10 + i*0x20`
- `+0x8` (`_nv016250rm`): `entry[8] = obj[0x7730]`
- `+0xf0` (`_nv016243rm`): `entry[0xc] = obj[0x7730]`, `entry[0x10] = obj[0x7734]` (gated on `dev->0x2120` byte `+0x97b`)

The sums are exact: `0x20 + 0x20*0x10 = 0x220` and `0x10 + 0x20*0x20 = 0x410`. The `+0x10` write only fits the 0x20-byte entry, which ties `_nv016243rm` to the `0x41d20` group.

**Source object.** `_nv059116rm` builds the 0x60-byte record `{+0 = 2, +0x58 = 0}`; `_nv059439rm` consumes it and success sets bit 0 of `obj+0x7734`. So `obj+0x7730` = table-`0x12` word and `obj+0x7734` bit 0 = "constructed".

Still open on this group: the other primary-entry fields (`+0..+7`, `+0xc`) and the 0x18-byte per-slot source records (`obj+8+i*0x18`). And still open from before: #23 unit (0x14 vs 0x0d), #258 unit (0x0d vs 0x03), and the #259-#261 `+0x1c` values, if you have them.
