# Live 88.00.48.00.02 VBIOS, class-0x25 capture, and the BIT 'P' image remap (2026-12-04)

Read-only VBIOS capture from the running stock 580.178.04 driver on the
V100-PCIE-32GB (`0000:02:00.0`), followed by a read-only stock-INIT capture
of the class-0x25 THERM group. The Bonsai route was stopped for the capture
window and restored; our tools performed no PCI config-space or MMIO writes.

## Live VBIOS

A small module mapped BAR0 and copied 512 KiB at `NV_PROM_DATA` (`0x300000`)
to debugfs (`tools/vbios-grab/vbios_grab.c`, unloaded after the read).

| object | sha256 |
|---|---|
| 512 KiB PROM read (live) | `7cf8768e1158e0f2ae157453d921df1dcb308a947aff027ee63a9de6d14cb503` |
| first 256 KiB of it (valid image) | `5fc8f90e9f0501e896470f36f21f76f8f30d00649a9f20e6b83eed0d0957d387` |
| 326.5 KB container file (reference) | `df2063e981f49d8a65920599b2fd51c47cbf64d16a2da5397c5b25443c217d2d` |

The 326.5 KB file is **not** the ROM: it starts with an `NVGI` container
header and the real image starts at `0xA00`. `raw[0xA00..0x40A00]` is
byte-identical to the live 256 KiB image. Its `0x2BE` is the container
header (`0x9c9e0002`), **not** the BIT `'P'` table; the P table is at
`image 0x2BE` (`raw 0xCBE`, `55 f2 01 00`). That container offset explains
the earlier "packed P v2" reading.

## Image list and expansion

Parsed with the repo's own `rom_descriptors::parse_owned_gv100` and
`gr_level::vbios_expansion`:

| image | offset | bytes | code |
|---|---:|---:|---:|
| 0 | `0x00000` | `0x0E400` | 0x00 |
| 1 | `0x0E400` | `0x11800` | 0x03 |
| 2 | `0x1FC00` | `0x10E00` | 0xE0 |
| 3 | `0x30A00` | `0x0DE00` | 0xE0 |
| 4 | `0x3E800` | `0x01200` | 0x70 |
| 5 | `0x3FA00` | `0x11600` | 0x70 |

`base = 0xE400` (first code-0 image length), `expansion = 0x1FC00 - 0xE400
= 0x11800` (first code-0xE0 image less the legacy length), matching
`Vbios::remap`: a BIT `'P'` pointer above `0xE400` gets `+0x11800`.

## Resolved BIT 'P' slots (live image)

BIT header `0x1B0`, `'P'` token v2 at `0x2BE`, declared size `0xA0`.

| slot | raw pointer | remapped | table |
|---|---:|---:|---|
| `0x20` | `0x1FE0E` | `0x3160E` | VFE 3.0 header (`30 07 19 0f 18 96 …`) |
| `0x28` | `0x20D9C` | `0x3259C` | P[10] power devices |
| `0x48` | `0x218F4` | `0x330F4` | P-slot-0x48 **fan management** (tag `0x10`, header 9, entry 5, count 32) |
| `0x50` | `0x21840` | `0x33040` | P[20] voltage devices |

**The class-0x25 table `0x12` is not P slot `0x48`.** The stock INIT
capture below shows the class-0x25 group carries the raw VBIOS
reader-ID-0x12 pointer **`0x1A5E0`** (a packed code-3 image table), while
P slot `0x48` resolves to the unrelated fan-management table at `0x330F4`.

## Stock class-0x25 THERM group (captured)

The live super-surface is cleared by the time the driver is up, and the
VFIO path is unavailable on this host (`iommu_groups = 0`; it would need
`intel_iommu=on` and a reboot). Instead, `tools/vbios-grab/poll2/bar2_poll2.c`
maps PCI resource 3 read-only and captures the group during a stock
`nvidia` module reload + first open:

- The group surface is relative to the super-surface BAR2 base
  (`pmu_bar2::surface_offset`, not zero): the stale mapping sat at
  `0x2000`, the fresh INIT at `0x8000`.
- The poller waits for the fresh-INIT zero transition (header or the
  surface-address word at `+0x10600`), then samples 48 times at ~100 us.
- All 48 fresh snapshots are byte-identical, so the group is stable:

```
01 ff 25 00  01 00  00 00  01 00 00 00  e0 a5 01 00  00 00 00 00
```

- E32 header `0x0025FF01` (class `0x25`), count 1, byte6 0, mask 1,
  **table `0x12` pointer `0x1A5E0` at `+0x0C`**.
- Primary region `0x220` bytes and copy-out `0x410` bytes are otherwise
  zero; the group is a single-entry header, not 0x20 filled entries.
- Capture: `stock-class25-fresh.bin`, 76,624 bytes, sha256
  `ef648c68e71a9de23fbde0eb6868073b92876b4100aae5758c15bc5545a205c0`.
- The table at `0x1A5E0` is high-entropy (the packed code-3 image); the
  group passes the raw pointer the PMU decodes, not the `+0x11800`
  expanded address.

The repo now has `CLASS25_SURFACE` / `CLASS25_REGION` /
`CLASS25_COPY_SURFACE` / `CLASS25_COPY_REGION` / `CLASS25_TABLE_12` /
`CLASS25_HEADER` and `emit_class25`, with a test asserting the captured
20-byte header and the zero-filled 0x220/0x410 regions. The remaining
piece for the INIT client loop is the group's request/client callback,
not the group bytes.

A first poller revision (`bar2_poll`) returned from its kthread after the
capture, so `kthread_stop` at unload oopsed; `bar2_poll2` keeps the thread
alive until `kthread_should_stop` and unloads cleanly (`rmmod = 0`). The
oopsed first module is still stuck at refcount -1 and the kernel is
tainted; a maintenance reboot is recommended to clear it.

## Super-surface readback

The live class-0x25 surfaces (`0x3C8C0`, `0x41D20`) and the nine known PWR
group surfaces in PCI resource 3 read back zero: the stock driver clears
the posted groups. The stock-INIT window above samples them before that
clear at the fresh BAR2 base.

No hardware writes; the route was stopped and restored (Bonsai ready,
250 W, ECC on, `sm70-guard.sh` PASS).
