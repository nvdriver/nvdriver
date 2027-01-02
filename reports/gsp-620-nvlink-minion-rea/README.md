# GSP-RM 620 on Turing: NVLink controller MINION across unload, boot and sleep

Evidence for the stock divergence "the NVLink unit is reset before GSP-RM starts on Turing". Addresses are those of the
GSP-RM ELF in `gsp_tu10x.bin` 620.73.04; names are ours. 620.85.02 has matching code at other addresses: the opcodes
and registers of the first 28 to 288 instructions of eight of these functions are equal, with immediates masked. It was
not decompiled.

## Static analysis [A]

| Address | Function | What it does |
|---|---|---|
| `0x497ad24` | NVLink unload | calls each unit's MINION unload |
| `0x497f2bc` | MINION unload | reaches `0x471a994` and `0x470a0a4`, which only mask interrupts and interfaces: MINION's falcon configuration (`0x4976d78`) has no reset through PMC, and its reset hook (`0x4df3ecc`) is empty |
| `0x4980d08` | NVLink unit reset | asserts and releases the unit's PMC reset; runs at unload only if two flags are set |
| `0x497ab70` | delay of that reset | 8 us (`0x1f40` ns) after switching off and after switching on. nvidia_rs waits 20 us, the value used on the card |
| `0x49770fc` | "MINION runs" | low byte of the status at base + `0x6830` is 1, and bit 4 of the word at base + `0x6008` is clear. nvidia_rs resets whenever the low byte of the status is not 0 |
| `0x4df9ba8` | NVLink properties | sets those flags for chip index 10 and up (GA100 and later), never for Turing |
| `0x49945c8` | MINION boot | if MINION already runs, it only fills the image descriptor (`0x4993fc4`) and never fetches the image |
| `0x4978000` | links out of reset | bits 8 and 9 of the word at base + `0x140`; `0x497806c` sets them, `0x497b540` clears them |
| `0x4986590` | link state | low byte of the DLPL's first word, no check for an error word |
| `0x4986c8c` | caller of both | reads the state only of links that are out of reset |
| `0x4f5f620` | GSP-RM init | frees the record of the boot's firmware files at its end (`0x4f60494`); the fetch callback stays registered |
| `0x4f47410` | fetch callback | checks offset and length against the freed record: status 0x5b, which the MINION boot turns into 0x75 |

The open 620.85.02 source agrees with the flags: `PDB_PROP_KNVLINK_LANE_SHUTDOWN_ON_UNLOAD` is false for Turing
(`g_kernel_nvlink_nvoc.c:233-241`).

580.178.04 [A]: `_nv043583rm` sets `0x0200_0000` in the PMC mask for NVLINK on GV100 (`src/nvidia/src/gpu/mc_reset.rs`).
That is the bit the device tables of the P100 and the RTX 2080 name for the IOCTRL (type 0x12, base `0xa00000`).

580.178.04 [A]: the link reset bits are the same. `_nv038059rm` is GSP-RM's `0x4978000` (word at base + `0x140`, shifted
right by 8, masked with 3), `_nv038407rm` is `0x497806c` and sets the bit. The HAL init `_nv005898rm` (`0xc5d4dc`) gives
both to the chips of mask `0x60`, TU102 and TU104 (named so in the open `g_kernel_nvlink_nvoc.c`).

## RTX 2080 (TU104, no NVLink bridge), replacement driver

- Before the reset MINION's status (`0xa06830`) is 1, both right after stock 620.85.02 and right after nvidia_rs. After the
  reset it is 0, and GSP-RM starts MINION itself.
- Real 30 s suspend to RAM, one per release, with an earlier test build that always reset the unit (same register writes
  and delays, no check of MINION's status): GSP-RM 620.73.04 and 620.85.02 come back. Without the reset 620.73.04 failed
  twice; with a function level reset of the GPU before the load it came back too. 620.85.02 was not tried without it.
- The same with the reset only when MINION runs, still without the check for a link that is up: both releases come back,
  also with a CUDA program that computes across the sleep. All these sleeps had the change that makes `sleep_save_vram`
  work on Turing; the reset alone does not make a sleep work. The check itself was only loaded, with both releases.
- GSP-RM 580.178.04 comes back without the reset.
- The unit's own table (from `0xa00000`) names two links, with their DLPL at `0xa10000` and `0xa18000` (type 11), as on
  GV100. Without a bridge their states read `0xbadf5602` and `0xbadf5601`. The unit's reset register (`0xa00140`) then
  reads 0, with both 620 releases running: both links are held in reset (read-only probe).

GSP-RM's two flags also mean that NVIDIA does not use this unit reset on Turing. We found no reason for it. The runs above
show that it works on a TU104 without a bridge, not more.

Not covered: a GPU with an NVLink bridge, stock's own reload followed by a sleep, 615.71.09, 621.73.03.
