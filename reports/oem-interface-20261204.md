# OEM driver → card/bus interface audit (2026-12-04)

Scope: how 580.178.04 (live branch) and 535.161.07 (2023 Volta branch) talk to
the GPU and over which buses, versus the Rust driver. Read-only; no hardware
access.

Sources: `nv-kernel.o_binary` 580 sha256 `5269a23f…`; 535.161.07 from
`/v/old-drivers` sha256 `d7a97d13…`; `/usr/src/nvidia-580.178.04` and the 535
kernel-open tree; live `lspci -vv` of `02:00.0`; `analysis/closed-driver-580/`.

## 1. PCIe config plane

| Item | OEM 580 | OEM 535 | Rust driver |
|---|---|---|---|
| enable | `pci_enable_device_mem` | same | same (`pci_driver.c`) |
| bus master | `pci_set_master` | same | same |
| MPS / MRRS / ASPM | never written by nv.ko | same | not written |
| AtomicOp | `pci_enable_atomic_ops_to_root` only when RM asks | same | not requested |
| FLR | `os_pci_trigger_flr` refuses | same | AER path, no FLR |
| BAR1 resize | **none** | **none** | `enable_resizable_bar = true` by default |
| MSI-X | up to `NV_RM_MAX_MSIX_LINES = 8` | same | cap `NV_RS_IRQ_MAX_VECTORS = 8` |
| DMA mask | `0xffffffff` at probe, then per-GPU width | same | 32-bit probe, then per-GPU width |
| AER | handler + slot reset | same | `error_detected`/`slot_reset`/`resume` |

Live link: BAR0 16 MiB, BAR1 32 GiB prefetchable, BAR3 32 MiB; MSI-X; ASPM
disabled; MPS 256 B / MRRS 512 B; 8 GT/s x16.

**Deviation:** only the BAR1 ReBAR resize. On this 32 GiB board BAR1 is already
the maximum aperture, so the call is effectively a no-op, but the OEM never
issues it. Default it off for OEM parity unless a small-BAR board needs it.

## 2. BAR / MMIO plane

- **BAR0 (16 MiB)**: register aperture. OEM maps it at `RmSetupRegisters`
  (first open); the probe only maps one page to read `PMC_BOOT_0/1/42`.
  First init accesses after the map are the chipset block at `0x88080` /
  `0x88114` (`clInitPcie`), then the reset block, PBUS, PMC, PFIFO, GR.
- **BAR1 (32 GiB)**: framebuffer + USERD. `nv->fb` and `nv->ud` are set by
  `KernelFifo` (`USERD` BAR1 window) in the first-open tail.
- **BAR3 (32 MiB, "BAR2" in RM)**: PMU/IMEM aperture. The PMU surface
  (0x207a00 bytes on GV100) is CPU-mapped here; the traced map is at
  `BAR2 0x8000` (`pmu-implementation-notes.md` §1).

Rust driver maps the same three resources: `bar0 = pci_iomap(0)`,
`bar2 = pci_iomap(3, bytes)`, BAR1 on demand (`pci_adapter.c`).

## 3. Card-facing bus: PMU queues

The GPU-side interface is the PMU surface in framebuffer plus its head/tail
registers, not a PCIe mailbox:

| Queue | Surface offset | Element | Head/tail |
|---|---|---|---|
| HPQ | `0x200` | 16 × `0x800` | head `0x10a800` |
| LPQ | `0x8200` | 16 × `0x800` | head `0x10a804` |
| MSGQ | `0x10200` | 16 × `0x40` | head `0x10a4c8` (PMU), tail `0x10a4cc` (driver) |

OEM INIT is a **client object loop**, not a flat RPC list:
`_nv051824rm` first drains 45 queued command nodes (`_nv053004rm`), then walks
the client list calling each vtable `+0x68`. The VOLT client's `+0x68`
(`_nv060688rm`) drains `0x2f` more. The trace shows **239 LPQ + 2 HPQ** before
SEC2 Load and 19 + 1 before FECS (241 total), covering Perf, Pmgr, Therm, Clk,
Volt and the other INIT clients.

Rust driver: the FBQ/HPQ transport, element format, INIT reply and
post/reply protocol are implemented and were validated against the original
(`pmu_fbq.rs`, `pmu-implementation-notes.md`). **It sends none of the 241
client commands** (declared deviation); after INIT it sends only the region
request and the three Falcon bootstraps. That is the largest card-visible
difference between the Rust driver and the OEM driver.

## 4. Other buses

| Bus | OEM | Rust driver |
|---|---|---|
| PMGR I2C | `RmI2cAddGpuPorts` after first open; board power/thermal clients | `pmgr_i2c` scans ports 0/2 then 1..9 for INA3221 |
| NVLink | SXM2 only (HSHUB/MINION/AN0); not on PCIe-32GB | boots NVLink where the board has it |
| ROM/SPI | VBIOS map + ACPI methods | `rom_*` adapters, same tables |
| DMA/IOMMU | system-memory descriptors, WPR, per-GPU DMA width | `dma_adapter`, `mmu` with the same width rule |

## 5. 2023 branch scan: 535.161.07

- Object: `/v/old-drivers/NVIDIA-Linux-x86_64-535.161.07/kernel/nvidia/nv-kernel.o_binary`,
  63.9 MB, sha256 `d7a97d13e04cee1be79da3ab2826f347ac451e8f075d422e2357656964a65b88`.
- RM symbol numbers are **not** stable across branches: 580's `_nv017931rm`
  descriptor writer is a different function in 535. The 535 equivalent is
  `_nv014906rm` at `0x75f510` (51 bytes), found by instruction pattern:
  `cmp r8w,cx; mov [rdx],0; cmovb r8d,ecx; mov [rdx+8],r9d; mov [rdx+2],r8w;
  mov [rdx+4],ecx; mov [rsi+0x4a],al; xor eax,eax; ret`.
- Same architecture: `max(arg4,arg5)` slots, surface at `+4`, size at `+8`,
  request byte at object `+0x4a` (580 uses `+0xa2`), two descriptors per
  constructor, copy-out second.
- 100 `_nv014906rm` registrations parsed. Super-surface offsets differ from
  580 (e.g. `0x6af10`, `0x74ea0`, `0x69cd0` vs 580 `0x3c8c0`, `0x3c4b0`,
  `0x394b0`), so the class map is **per-branch**; the 580 offsets cannot be
  reused.
- Kernel-open bus behavior is identical to 580 (atomics on request only,
  MSI-X cap 8, no ReBAR, `dma_mask = 0xffffffff` at probe).
- Firmware: only `gsp_tu10x.bin` / `gsp_ga10x.bin`; no V100 GSP image (V100 is
  PMU-only), so 535 and 580 use the same PMU path for this card.

## 6. BIOS

The card ROM `88.00.48.00.02` (P0 1380 MHz, P-State XBAR/SYS 1380, VFE slot 14
= 1912 MHz) is the same ROM for both branches; neither driver embeds a VBIOS.
The 2023 driver does not change the V/F source: the VFE table is the voltage
authority, and the PMU VOLT path is the writer.

## 7. Consequences

1. The card cannot be made to "think NVIDIA shipped a Rust driver" at the PCIe
   level by config-space mimicry alone; the OEM's config plane is almost empty.
   The observable difference is the **PMU command stream**.
2. V/F values are now OEM (184/1380, duty 75 = 768,750 uV); this removes the
   fork's +3 duty over-voltage and the 172 cap.
3. The next parity milestone is the INIT client loop: 45 queued nodes plus the
   per-client drains (VOLT 0x2f, and the Therm/Clk/Perf clients). Without it
   the PMU never receives the stock client set.
4. Do not hardcode 580 surface offsets for other branches; parse the map from
   the branch's own `_nv…rm` descriptor writer (pattern in §5).
5. Consider `enable_resizable_bar = false` on a 32 GiB BAR1 as the OEM-matching
   default.
