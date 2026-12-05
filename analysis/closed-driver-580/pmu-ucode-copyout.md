# PMU ucode: the copy-out halt at 0x1bad0

Local R&D artifacts (NVIDIA-copyright firmware; do not redistribute):

- `/home/master/.cache/driver-qa/pmu/gv100_pmu_ls.bin` (281.8 KiB LS image)
- `/home/master/.cache/driver-qa/pmu/pmu_ls.clean` (5.1 MiB disassembly)
- `/home/master/.cache/driver-qa/pmu/pmu_ls.dis` (same, ANSI-coloured)
- `/home/master/.cache/driver-qa/pmu/volt-region.txt`

## PC scaling

The window log's `PC 0x1bad` (ICD `0x15`) cannot be a byte address: the
instruction at byte `0x1bad` is inside the 4-byte `mov` at `0x1bacc`.
The value maps exactly to **byte `0x1bad0`** at 16 bytes per unit
(`0x1bad * 0x10 = 0x1bad0`), which is a valid instruction boundary.
Treat the logged PC as a 16-byte block address, or as `0x1bad0` with a
dropped zero.

## The halt site

```
0x1bac4: mov $r9 $sp
0x1bac7: add b32 $r9 $r9 0x24
0x1baca: ld b32 $r15 D[$r9]      ; r15 = *(sp+0x24)
0x1bacc: mov $r9 0x10e4
0x1bad0: ld b32 $r9 D[$r9]       ; r9 = *(D[0x10e4])   <-- fault
0x1bad2: mov b8 $r10 $r4
0x1bad4: cmp b32 $r15 $r9
0x1bad6: bra e 0x1badd
0x1bad9: lcall 0x1d82
0x1badd: mpopaddret $r4 0x14
```

`D[0x10e4]` is a DMEM pointer (a list head), not the request buffer.
The fault is a **bad DMEM pointer**, and the halt's `r14 = 0xc1dc` is
consistent with that pointer value. The same routine drains a queue:
compare the head with a sentinel, call `0x1d82`, return.

This is the copy-out **response/status path**, not the PCIe transport.
Changing the request header count from 8 to 16 moved the failure from
`0x56 NOT_SUPPORTED` to `0x65 TIMEOUT` with `head == tail`, i.e. the
PMU consumed the request and then walked a bad list. The request shape
still does not match what the ucode expects for four type-2 devices.

## The VOLT type check at 0x25d80

```
0x25d80: ld b8 $r9 D[$r12]       ; r9 = byte at D[r12]
0x25d82: bra b8 $r9 0x2 e 0x25d9a ; if r9 == 2, continue
0x25d86: cmp b8 $r9 0x2
0x25d89: bra b 0x25da4
0x25d8c: sub b8 $r9 $r9 0x4
...
```

This matches the earlier finding: the VOLT handler checks a byte at
`r12` against `2`. The host-side probe read `D[0x528] = 0x102` (low byte
2) but the PMU still fell through, so the probe's DMEM address/base was
wrong, not the ucode check.

**Do not change the surface entry's byte 0 to 2.** The stock surface
read-back (issue #136) starts `03 .. 80, 300000, ...`; byte 0 is the
board object's `super.type` (3), and our `write_volt_device_pwm_entry`
matches it. The ucode's `== 2` check is on the internal request object,
not the surface entry. The earlier "one-byte test" idea was a misread.

The same region independently confirms the super-surface offsets used
by the driver: `0x1e4b50` (VOLT_DEVICE) at `0x25efa` and `0x1e5770`
(VOLT_RAIL) at `0x25e26`.

## The shape difference is only the header count/mask

The reference span (#405 tests) and our builder are byte-identical
except for two fields:

| field | reference (mask 0x83) | our board (mask 0x83ff) |
|---|---|---|
| `+0x04` slots | 8 | 16 |
| `+0x08` mask | 0x83 | 0x83ff |

The `0xc10` sub-group (`01 ff ff 00`, count 7, mask 0) is the same.
History: count 8 + mask 0x83ff -> `0x56 NOT_SUPPORTED`; count 16 +
mask 0x83ff -> the `D[0x10e4]` fault. The status path appears to support
only the reference's 8 device slots; the 16-device mask is not
representable.

## Five VOLT super-surface offsets in the ucode

The firmware itself references every region the driver models:

| offset | region | ucode site |
|---|---|---|
| `0x1e4b50` | VOLT_DEVICE primary | `0x25efa` |
| `0x1e5770` | VOLT_RAIL primary | `0x25e26` |
| `0x1e5360` | VOLT_POLICY primary | `0x2601b` |
| `0x1e6da0` | VOLT_RAIL copy-out | `0x24e94` |
| `0x1e6190` | VOLT_POLICY copy-out | `0x254d6` |

This independently confirms the `pmu_objvolt` five-region model and the
`0x207a00` super-surface layout from the firmware side.

## PMGR offsets in the ucode

The same firmware references the nine-group surfaces:

| offset | region | ucode site |
|---|---|---|
| `0x203b0` | PWR_DEVICE primary | `0x11aa1` |
| `0x38690` | PMGR copy-out | `0x18037` |
| `0x1b6e0` | first PMGR group | `0x17046` |
| `0x132b0` | PWR_POLICY | `0x1714a` |
| `0x1bcf0` | PWR_CHANNEL | `0x1727b` |

This confirms the nine-group super-surface constants are the firmware's
own addresses, not just the host builder's.

## Consequence

- The copy-out failure is a **ucode shape/state** problem, and the
  four-device status read is not usable on this board with the reference
  shape. Keep `v100_pmu_copyout=0`. The power read is not needed for the
  voltage/1380 goal; do not spend more windows on it until a native
  four-device stock span exists.
- A useful ask for #136: a V100-PCIE-32GB (mask `0x83ff`) stock
  copy-out region read-back, or the ucode's expected list layout at
  `D[0x10e4]`.
- The ucode image is now available locally for the VOLT func-2 handler
  and the task-stack analysis; it does not need a hardware window to
  read.
