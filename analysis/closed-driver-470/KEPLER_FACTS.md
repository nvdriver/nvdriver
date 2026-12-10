# Kepler bring-up: derived facts from the 470 oracle

Date: 2026-12-10
Oracle: NVIDIA 470.256.02 `nvidia.ko` (kernel) and `nvidia-uvm.ko` (UVM), both
from the target host, both unstripped.
Card: GeForce GTX 770, GK104 (`10de:1184`), 2 GiB.

Every value below was read out of the oracle with the Ghidra scripts in
`scripts/`; the raw output is in `evidence/`.

## 1. Architecture family and boot encoding

The 470 kernel module names its RM class implementations per architecture family.
The families it names, and their symbol counts:

| Family | Symbols | Meaning |
|---|---:|---|
| `GK10` | 41 | Kepler GK10x (GTX 770, GTX 680, GTX 760) |
| `GK11` | 3 | Kepler GK11x (GTX 780 Ti, TITAN) |
| `GM20` | 3 | Maxwell GM20x |
| `GP10` | 3 | Pascal GP10x |
| `GV10` | 4 | Volta GV100 |

That is the 470 line's architecture enum: five families, Kepler first.

**The project's `ArchFamily` starts at Maxwell1.** Its boot0 architecture field
encoding (from `src/nvidia/src/uvm/interface_abi.rs`) is:

```
0x110..=0x11f  Maxwell1
0x120..=0x12f  Maxwell2
0x130..=0x13f  Pascal
0x140..=0x15f  Volta
...
```

Kepler therefore needs a new family below `Maxwell1`. The 470 module compares the
architecture against **`0x100`** in **23** distinct compare sites (`KeplerBoot42.java`),
which is one nibble below Maxwell1's `0x110` and matches the encoding exactly:

```
0x100..=0x10f  Kepler (GK10x)
```

So the derivation is: **`boot0` architecture `0x100` = Kepler**, and the 9-bit
implementation field distinguishes GK10x from GK11x, exactly as it distinguishes
GP100 from GP102 in the existing code.

### UVM class IDs

The 470 module compares against `0x10b5` and `0x106f` (the 470-era equivalents of
the project's `0xb0b5`/`0xb0c0` and `0xa16f` for Maxwell1):

| | 470 (Kepler) | project, Maxwell1 (580) |
|---|---|---|
| host / compute class | `0x10b5` | `0xb0b5` / `0xb0c0` |
| channel class | `0x106f` | `0xa16f` (KEPLER_CHANNEL_GPFIFO_B) |

## 2. The Kepler HAL surface

42 symbols name a Kepler generation in the 470 kernel module: 39 for `GK104`, 3 for
`GK110`. They are the concrete bodies a Kepler target has to reproduce, and the
addresses in their names are directly usable as decompilation targets.

By subsystem:

| Subsystem | Symbols | What it covers |
|---|---:|---|
| `bus` | 12 | FB segment create/destroy, FB aperture map/unmap, BAR1 init, instblk init, RM aperture update, perf buffers, IFB init, flush |
| `fifo` | 9 | channel alloc/free, HW state alloc, commit engine context, set channel in use, channel group enable/disable (GK110) |
| `flcn` | 6 | falcon wait-for-reset, load ucode, bootstrap OS, bootstrap with no loader, enable, halt |
| `sec` | 5 | HDCP key decrypt, DH key exchange setup / poke / can-start |
| `rc` | 4 | watchdog init / teardown / pushbuffer init / watchdog |
| `dma` | 3 | map buffer, free mapping, alloc mapping |
| `gr` | 2 | wait idle, wait idle for SW method |
| `_memmgr` | 1 | scrub memory CPU-side |

`fifo` and `flcn` are the two that differ most from Maxwell, and they are exactly the
subsystems the project already flags as incomplete for Maxwell (FECS/GPCCS boot in
#645, 8-byte runlists in #643). Kepler is a different generation again: the `flcn`
bodies here include `flcnBootstrapWithNoLoader`, which is not a Maxwell concept.

## 3. Kepler page-table geometry (from `nvidia-uvm.ko`)

The 470 UVM module carries a **dedicated Kepler page-table implementation**, with
Pascal-shaped but distinct function names:

```
entry_offset_kepler        entry_size_kepler
entries_per_index_kepler   index_bits_kepler_64 / index_bits_kepler_128
alloc_4k_kepler            alloc_64k_memory_kepler / alloc_128k_memory_kepler
allocation_size_kepler_64  allocation_size_kepler_128
page_sizes_kepler_64       page_sizes_kepler_128
```

Decompiled constants (`KeplerPageGeom.java`):

| Function | Value | Meaning |
|---|---|---|
| `entry_size_kepler` | `MOV EAX,0x8` | **8 bytes per page-table entry** |
| `index_bits_kepler_64` | `MOV EAX,0xa` / `MOV EAX,0xe` | **10 index bits** for 64 KiB pages, **14** for 128 KiB |
| `index_bits_kepler_128` | `MOV EAX,0xd`, then `LEA EAX,[RAX+RAX*4+0xa]` | base **13**, +5x the 64 KiB index bits |
| `entry_offset_kepler` | `CMP ESI,0x1000` | distinguishes the 4 KiB case |

So Kepler is a **new page-table format**, not Maxwell's "MMU v1": 8-byte entries (the
project's Ver1 uses 8-byte PDB/PTD entries too, but with a different level structure and
no 64/128 KiB big-page variants), and it supports 64 KiB and 128 KiB pages with 10 and 14
index bits respectively.

`MmuFormat` in `src/nvidia/src/gpu/chip_arch.rs` currently has Ver1/Ver2/Ver3 and its
`match` is exhaustive, so a Kepler arm has to be added. The evidence says Kepler needs
its own variant, not a reuse of Ver1.

## 4. The kernel module only carries UVM stubs

Worth recording because it changes where the work is: the 470 kernel module exports
UVM *interface* functions only (`nvUvmInterfaceSetPageDirectory`,
`nvUvmInterfacePmaAllocPages`, ...), while the page-table implementation lives in the
separate `nvidia-uvm.ko`. A Kepler target therefore needs **both** modules analysed:

| Artifact | Size | Symbols | Contains |
|---|---:|---:|---|
| `nvidia.ko` | 42.7 MB | 38,640 `_nv*rm` | RM classes, the Kepler HAL bodies, boot/id decode |
| `nvidia-uvm.ko` | 2.6 MB | 3,379 functions | the page-table implementation, VA-space setup |

`nvidia-uvm.ko` is also unstripped, and its 470 tree carries the `nvidia-uvm` source
names in the symbols (`uvm_gpu_init_va_space`, `allocate_page_table`,
`allocation_sizes_for_big_page_size`), which makes the 580-era `uvm_maxwell.c`
comparison in the project directly applicable.

## 5. What is still unknown

- The per-chip HAL **slot table**. The 470 module selects a HAL slot per chip, but the
  table was not located by symbol shape; `KeplerArchMap.java` lists the candidate
  read-only data blocks for a follow-up pass.
- The **firmware bundle**. The 470 module loads `nvidia/470.256.02/gsp.bin` (the GSP-RP0
  image, which Kepler uses in place of the per-chip `.fw` packs the 580 line uses for
  Maxwell/Pascal). The project's `extract_gv100_firmware.py` recovers `gm20x.fw` and
  friends from the 580 `nv-kernel.o_binary`; Kepler would need the equivalent recovery
  from the 470 module, and it is not yet clear whether a separate bundle is required or
  whether the GSP-RP0 image covers it.
- The **RM control table** for the 470 line. The project's
  `tools/build_parity_ledger.py` reports 2,107 controls for 580; 470 will differ, and
  the 470 module's control names are the source.
- Whether the **ACR/PMU/FECS boot sequence** for Kepler matches any existing path.
  The 470 module's `flcn` bodies (6, including `flcnBootstrapWithNoLoader`) suggest it
  does not.

## 6. How this was produced

```sh
export GHIDRA_INSTALL_DIR=/mnt/build/ghidraStuff/ghidra_12.2_PUBLIC   # >= 12.2 required
export JAVA_HOME=/opt/openjdk-bin-21.0.8_p9

analyzeHeadless analysis/closed-driver-470/projects/kepler470 kepler470 \
    -import analysis/closed-driver-470/nvidia.ko
analyzeHeadless analysis/closed-driver-470/projects/kepler470 kepler470 \
    -import analysis/closed-driver-470/nvidia-uvm.ko

python3 analysis/closed-driver-470/tools/kepler_rea.py \
    --project analysis/closed-driver-470/projects/kepler470
```

The Ghidra project and the two `.ko` files are build products and are not committed;
`projects/README.md` records how to recreate them.
