# GM107 BIT 'I' cold-POST replay data (GTX 750 Ti, stock 580.178.04)

Two captures of the stock 580.178.04 driver cold-POSTing an EVGA GeForce GTX 750 Ti (`10de:1380`, subsystem `3842:3751`, VBIOS `82.07.32.00.50`) as the first driver after power-on, recorded as QEMU VFIO BAR0 events. They contain register accesses only (no PROM-window or PRAMIN reads, so no ROM bytes).

| File | SHA-256 | Accesses |
|---|---|---|
| `stock-post-a.tsv` | `94050c6e71ff6f17bb40bfce7125538546c6a51fb87fbf28df9f14b76397bb57` | 1,524 (439 R, 1,085 W) |
| `stock-post-b.tsv` | `aae4bc6bfe5c936b36dcb267971de95dd5336e5c0720de2af45f79b1a35783c2` | 1,524 |

Columns: `qemu_log_line` (line in the original QEMU log), `op` (`R`/`W`), `bar0_offset`, `value`. Each window runs from the first `0x2240c` read to the final `0x2240c = 0x2` write: two reads of 0, a write of 0, six clock-preparation accesses, then the BIT 'I' scripts (1,079 script writes). The two runs issue the same accesses in the same order; two write values and 58 read values differ, so replay each capture with its own reads.

## ROM

The ROM is not included. The scripts and every table they read are byte-identical in a public image of the same VBIOS version:

- modbios.io `evga-gtx-750-ti-2048-1737771700` (EVGA GTX 750 Ti 2 GB, VBIOS `82.07.32.00.50`, subsystem `3842:3753`), file SHA-256 `576a9bff11dc10e0ab8c71a0be0cb2b7f6acf17867af3ce272c60c9f60f3711c`.
- The PCI image starts at file offset `0x600` (IFR prefix) and is `0xf600` bytes long; that image has SHA-256 `c49b914adbebf8a71f7d79f2225de0bf42a66b3d9e87298431dbb2eedb26b96d`. BIT 'I' script table at `0x4bde`, first script at `0x9189`.
- Against the captured board's ROM it differs only in the subsystem ID, the BIT 'P' boost and clock-step tables and the checksum.

## Replay method used to check this data

A mock BAR0 answers each read with the next captured read value for that offset, in capture order. When an offset's queue is empty, it returns the interpreter's last write to it, else the last captured read, else 0. It flags every read that did not come from the queue. Delays use the executor's own budget. GPIO goes through `PrimaryGpio::apply_defaults`.

Result at PR #693 head `11640141b` (offline, 2026-12-18), for both captures and for both the captured board ROM and the public image above:

- Unmodified, execution stops at `UnknownOpcode { opcode: 0x69 }` (INIT_IO) at ROM `0x921c`, after 23 script writes. Stock performs no BAR0 access for this INIT_IO (port `0x3c3`, the VGA enable port, which nouveau also special-cases).
- With only that INIT_IO handled as no BAR0 access, all **1,079 of 1,079** stock script writes are reproduced in order with equal values, including the final `0x2240c = 0x2`.
- The executor also emits three writes that are absent from the captures: `0x88610`, `0x88088` and `0x88150`. These are the PCI config mirror at BAR0 `0x88000`. QEMU routes those writes to config space, so the BAR0 trace cannot show them. They are not interpreter differences.
