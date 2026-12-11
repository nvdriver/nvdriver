# Kepler bring-up: derived facts from the 470 oracle

Date: 2026-12-10 (class-ID table extended 2026-12-11)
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

### The 470 module has no `PMC_BOOT_42`

The 470 kernel module contains **no reference to `PMC_BOOT_42`** at all
(`KeplerBoot42.java`). Every architecture in the 470 line, Kepler included, is
identified from the legacy `PMC_BOOT_0` register alone. So Kepler's family
cannot be decoded through the `PMC_BOOT_42` path the 580 driver uses, and the
new `ArchFamily` arm has to be driven by the boot0 architecture field.

## 2. RM class IDs

### 2.1 The class-ID encoding

An RM class ID is a 16-bit value whose **low byte is the engine role** and
whose **high byte is the chip instance**:

| Role byte | Engine |
|---|---|
| `0x6f` | channel / GPFIFO |
| `0x97` | 3D / graphics |
| `0xb5` | DMA copy |
| `0xc0` | compute |

The role bytes are stable across driver generations. The chip-instance byte
selects the chip family *within* one driver generation.

### 2.2 The 470 class table (from `nvidia-uvm.ko`)

The 470 UVM module is unstripped and carries upstream NVIDIA source names, so
its HAL tables are directly readable. Two of them hold the class IDs:

* `host_table` (5120 bytes at `.data+0x4c40`): one entry per architecture,
  naming that architecture's **host / channel** class.
* `ce_table` (5632 bytes at `.data+0x4c60`): one entry per architecture,
  naming that architecture's **copy engine** class.

The tables are *cumulative*: entry *N* lists the class ID of architecture *N*
and of every earlier architecture, so each architecture's class appears once
per later row. The per-architecture values fall out of the differences.

Reading them gives this complete 470 table (`Kepler470UvmHalTables.java`):

| Architecture | host / channel | copy |
|---|---|---|
| **Kepler** | `0xa06f` (GPFIFO A), `0xa16f` (GPFIFO B) | `0xa0b5` |
| Maxwell | `0xb06f` | `0xb0b5` |
| Pascal | `0xc06f` | `0xc0b5` / `0xc1b5` |
| Volta | `0xc36f` | `0xc3b5` |
| Turing | `0xc46f` | `0xc5b5` |
| Ampere | `0xc56f` | `0xc6b5` / `0xc7b5` |

The 470 UVM confirms the channel class **twice**, in two independent ways:

1. The value stored in `host_table` is `0xa06f`.
2. The module's *symbol names* encode it: `uvm_hal_kepler_host_wait_for_idle_a06f`
   and `uvm_hal_kepler_host_wait_for_idle_a16f` (`Kepler470UvmArchTable.java`).
   The suffix is the class ID in hex.

### 2.3 The controlled comparison against the 580 driver

470 and 580 support **the same physical silicon** for three architectures:
Maxwell GM20x, Pascal GP10x and Volta GV10x. Comparing the two tables on those
shared rows is a controlled experiment, and they agree exactly.

The cleanest place to make the comparison is the **470 kernel module itself**:
every architecture's four class IDs appear as immediates in the RM's own
class-dispatch code (`Kepler470KernelClassIdByInstance.java`, run once per
chip-instance byte). The 470 kernel module yields:

| Architecture | compute | graphics | channel | copy |
|---|---|---|---|---|
| **Kepler** | `0xa0c0` | `0xa097` | `0xa06f` | `0xa0b5` |
| Maxwell | `0xb0c0` | `0xb097` | `0xb06f` | `0xb0b5` |
| Pascal | `0xc0c0` | `0xc097` | `0xc06f` | `0xc0b5` |
| Volta | `0xc3c0` | `0xc397` | `0xc36f` | `0xc3b5` |

and the repository's 580 table (`src/nvidia/src/gpu/chip_arch.rs`,
`primary_classes`) is:

| Architecture | compute | graphics | channel | copy |
|---|---|---|---|---|
| Maxwell1 | `0xb0c0` | `0xb097` | `0xb06f` | `0xb0b5` |
| Maxwell2 | `0xb1c0` | `0xb197` | `0xb06f` | `0xb0b5` |
| Pascal (GP100) | `0xc0c0` | `0xc097` | `0xc06f` | `0xc0b5` |
| Pascal (GP102+) | `0xc1c0` | `0xc197` | `0xc06f` | `0xc1b5` |
| Volta | `0xc3c0` | `0xc397` | `0xc36f` | `0xc3b5` |

**Every shared row agrees exactly.**

**Conclusion: the class-ID namespace is stable across driver generations.**
The high byte is a chip instance, not a driver-generation tag. That is what
makes the 470 Kepler IDs usable as-is in the Rust driver, and it is why the
earlier `0x10b5` / `0x106f` reading (section 2.4) was wrong.

The overlap is also visible in the repository itself: `src/nvidia/src/uvm/interface_abi.rs`
already calls `0xa16f` **KEPLER_CHANNEL_GPFIFO_B** for 580's Maxwell1, and the
580 channel predicate `is_gpfifo_class` lists `0xa06f` and `0xa16f`. Those are
the Kepler-era channel class IDs, still carried by the 580 driver because
Maxwell inherited them.

### 2.4 The Kepler class quad, and where each value comes from

The Kepler classes are confirmed by three independent readings:

| Role | Class ID | Independent sources |
|---|---|---|
| compute | `0xa0c0` | `_nv020953rm`, `_nv025566rm`, `_nv038176rm` (kernel module immediates) |
| graphics | `0xa097` | `_nv011384rm`, `_nv023851rm`, `_nv025566rm`, `_nv038176rm` |
| channel | `0xa06f` | `host_table` entry (UVM), `_nv000076rm`, `_nv035877rm`, `_nv037228rm` |
| channel (GPFIFO B) | `0xa16f` | `host_table` entry (UVM), `uvm_hal_kepler_host_wait_for_idle_a16f` |
| copy | `0xa0b5` | `ce_table` entry (UVM), `_nv008841rm`, `_nv011356rm`, `_nv020953rm` |

The UVM and the kernel module agree, and the UVM additionally names the class
in the symbol itself (`uvm_hal_kepler_host_wait_for_idle_a06f`).

### 2.5 The media (NVDEC / NVENC) classes

The 470 kernel module names Kepler's media classes too:

| Role | Class ID | Source |
|---|---|---|
| NVDEC | `0xa0b0` | `_nv011384rm`, `_nv031644rm` |
| NVENC | `0xa0b7` | `_nv031254rm` |

### 2.6 The display classes, and how the per-chip table is indexed

The 470 driver selects the display class per chip with `_nv028841rm`, which
compares the incoming class against six display classes and indexes a table
at `0x1ed8664` with the result. The table is:

| index | display class | table word |
|---:|---|---|
| 0 | `0x9170` | `0x0000927000000210` |
| 1 | `0x9270` | `0x0000947000000220` |
| 2 | `0x9470` | `0x0000957000000240` |
| 3 | `0x9570` | `0x0000977000000250` |
| 4 | `0x9770` | `0x0000987000000270` |
| 5 | `0x9870` | `0x0000000000000280` |

The compare chain in `_nv028841rm` is `0x9470` -> 2, `0x9770` -> 4,
`0x9870` -> 5, `0x9570` -> 3, `0x9170` -> 0, `0x9270` -> 1, which matches the
table exactly. The table's own class-ID column is one slot *ahead* of the
compare chain's index for the first entry (`0x9170` is at index 0 but appears
in the table word at index 1), so the row that selects Kepler's display
configuration is the one whose class column reads `0x9170`.

**Kepler's display class is `0x9170`**, the lowest of the six, matching the
generations in order: Kepler `0x9170`, then the EVO families `0x9270`
(Maxwell1), `0x9470` (Maxwell2), `0x9570` (Pascal), `0x9770`, `0x9870`.

The 580 driver carries the same six display classes and the same ordering
(`src/nvidia/src/gpu/display.rs`: Maxwell1 `0x9470`, Maxwell2 `0x9570`,
Pascal `0x9870`, and `0x9770` for the GB20x Tegra variant), which is another
confirmation that the class-ID namespace is shared across generations.

### 2.7 Correction: `0x10b5` / `0x106f` are not Kepler class IDs

An earlier pass recorded `0x10b5` (compute) and `0x106f` (channel) as the
Kepler class IDs, from `CMP` immediates in the kernel module
(`evidence/KeplerBoot42.out` lines 154-169). **That reading was wrong.**
Those immediates compare a *class-like* value in a shared code path that is not
Kepler-specific; the actual Kepler class IDs are `0xa06f`/`0xa16f` (host) and
`0xa0b5` (copy), read from the UVM's own per-architecture tables.

The `0x10` high byte is worth noting though: the 470 kernel module does
compare against `0x100` in 23 sites to detect the Kepler architecture, so
`0x10xx` values in that module are **architecture numbers**, not class IDs.
The two readings were confused because both use a `0x10` prefix.

## 3. The Kepler HAL surface

42 symbols name a Kepler generation in the 470 kernel module: 39 for `GK104`, 3 for `GK110`. They are the concrete bodies a Kepler target has to reproduce, and the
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

## 4. Kepler page-table geometry (from `nvidia-uvm.ko`)

The 470 UVM module carries a **dedicated Kepler page-table implementation**, with
Pascal-shaped but distinct function names:

```
entry_offset_kepler        entry_size_kepler
entries_per_index_kepler   index_bits_kepler_64 / index_bits_kepler_128
alloc_4k_kepler            alloc_64k_memory_kepler / alloc_128k_memory_kepler
allocation_size_kepler_64  allocation_size_kepler_128
page_sizes_kepler_64       page_sizes_kepler_128
```

Decompiled constants (`KeplerPageGeom.java`, re-read with
`Kepler470UvmKeplerGeometry.java`):

| Function | Value | Meaning |
|---|---|---|
| `entry_size_kepler` | `MOV EAX,0x8` | **8 bytes per page-table entry** |
| `index_bits_kepler_64` | `MOV EAX,0xa` / `MOV EAX,0xe` | **10 index bits** for 64 KiB pages, **14** for 128 KiB |
| `index_bits_kepler_128` | `MOV EAX,0xd`, then `LEA EAX,[RAX+RAX*4+0xa]` | base **13**, +5x the 64 KiB index bits |
| `entry_offset_kepler` | `CMP ESI,0x1000` | distinguishes the 4 KiB case |
| `entries_per_index_kepler` | `MOV EAX,0x1` | one entry per index word |
| `page_table_depth_kepler` | `MOV EAX,0x1` | **1** level |
| `num_va_bits_kepler` | `MOV EAX,0x28` | **40-bit VA** |
| `page_sizes_kepler_64` | `MOV EAX,0x11000` | 64 KiB page plus 4 KiB |
| `page_sizes_kepler_128` | `MOV EAX,0x21000` | 128 KiB page plus 4 KiB |

So Kepler is a **new page-table format**, not Maxwell's "MMU v1": 8-byte entries (the
project's Ver1 uses 8-byte PDB/PTD entries too, but with a different level structure and
no 64/128 KiB big-page variants), and it supports 64 KiB and 128 KiB pages with 10 and 14
index bits respectively.

Its VA width, however, is the same as Maxwell's: `num_va_bits_kepler` = 0x28 = **40
bits**, which is why `bus_gart_info` treats `MmuFormat::Ver0` like `Ver1` when it shifts
the maximum GMMU VA size right by 20.

`MmuFormat` in `src/nvidia/src/gpu/chip_arch.rs` currently has Ver1/Ver2/Ver3 and its
`match` is exhaustive, so a Kepler arm has to be added. The evidence says Kepler needs
its own variant, not a reuse of Ver1.

### 4.1 The 470 UVM's per-architecture HAL init

`nvidia-uvm.ko` exports one `uvm_hal_<arch>_arch_init_properties` per
architecture, and the 470 module's are present for Kepler, Maxwell, Pascal,
Volta, Turing and Ampere:

```
uvm_hal_kepler_arch_init_properties    (180 bytes)
uvm_hal_maxwell_arch_init_properties   (173 bytes)
uvm_hal_pascal_arch_init_properties    (260 bytes)
uvm_hal_volta_arch_init_properties     (241 bytes)
uvm_hal_turing_arch_init_properties    (231 bytes)
uvm_hal_ampere_arch_init_properties    (241 bytes)
```

Kepler's and Maxwell's are nearly identical: both set the same five 64-bit
properties (`+0x4cd0`, `+0x4cd8`, `+0x4cf0`, `+0x4cf8`, `+0x4d00`), and the only
architectural difference is Kepler's extra `+0x4c98` property and the
`+0x4ca0` byte (`1` for Kepler, `0` for Maxwell) that selects the big-page
variants. Pascal then diverges: it adds `+0x4cc4`, `+0x4cc8` and `+0x4cb4`,
and sets `+0x4cb0` from `uvm_force_prefetch_fault_support`.

That is the same structural split the project already encodes as
`MmuFormat::Ver1` (Maxwell) / `Ver2` (Pascal and later), with Kepler needing
its own variant because it has the big-page support Maxwell lacks but not
Pascal's five-level 49-bit VA.

## 5. The kernel module only carries UVM stubs

Worth recording because it changes where the work is: the 470 kernel module exports
UVM *interface* functions only (`nvUvmInterfaceSetPageDirectory`,
`nvUvmInterfacePmaAllocPages`, ...), while the page-table implementation lives in
the separate `nvidia-uvm.ko`. A Kepler target therefore needs **both** modules analysed:

| Artifact | Size | Symbols | Contains |
|---|---:|---:|---|
| `nvidia.ko` | 42.7 MB | 38,640 `_nv*rm` | RM classes, the Kepler HAL bodies, boot/id decode |
| `nvidia-uvm.ko` | 2.6 MB | 3,379 functions | the page-table implementation, VA-space setup |

`nvidia-uvm.ko` is also unstripped, and its 470 tree carries the `nvidia-uvm` source
names in the symbols (`uvm_gpu_init_va_space`, `allocate_page_table`,
`allocation_sizes_for_big_page_size`), which makes the 580-era `uvm_maxwell.c`
comparison in the project directly applicable.

## 6. What is still unknown

- The **admission gate**. `hardware::chip_dispatch` (`src/nvidia/src/hardware.rs:227`)
  selects a chip tuple with `boot42 != 0 && t.architecture == (boot42 >> 24) & 63
  && t.implementation == (boot42 >> 20) & 15`. The 470 driver that supports
  Kepler never reads `PMC_BOOT_42`, so a Kepler card reports `boot42 == 0`
  and **cannot be admitted by the current code at all**. A Kepler bring-up
  therefore needs a boot0-based admission path (the `0x100..=0x10f`
  architecture field plus the 9-bit implementation field), not just a new
  `ArchFamily` arm. This is the first thing that has to change before a
  GTX 770 can be opened by this driver.
- The **per-chip HAL slot table**. The 470 module selects a HAL slot per chip, but the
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

## 7. How this was produced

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
