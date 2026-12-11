# Kepler in nvdriver: upstream status, and what a Kepler target would actually require

Date: 2026-12-10
Checked against `origin/master` at `7f9cbe7d` and the live GitHub issue/PR list.

## The short version

**Kepler support is a known, open, unstarted upstream request: issue #5, "Kepler
support"** (opened by Rito95-bot, 16 comments, label `needs volunteer`).

The maintainer's stated position (ehartford, issue #5):

> Right now our hardware bring-up focus is **Volta (GV100)** and
> **Turing–Blackwell (GSP-RM)**, followed by **Maxwell & Pascal** (which share
> the 580.178.04 RMAPI/non-GSP architecture).
>
> Kepler (`GK10x`/`GK110`/`GK208`) was dropped in R470 and has an older
> pre-Maxwell MMU/FIFO/PMU register set, so it's not on the immediate roadmap —
> but we'll keep this issue open to gauge community interest and coordinate if
> contributors with Kepler hardware want to tackle a Kepler HAL.

The README is explicit about scope:

> Pre-Maxwell GPUs (Kepler, Fermi, Tesla) are outside the `580.x` driver scope.

So a Kepler target is a **new scope decision for the project**, not an
extension of existing work. It cannot be landed as a follow-up to the current
Maxwell/Pascal effort; it needs a maintainer decision.

## What already exists that a Kepler target would build on

### Maxwell (GM107) is the closest architectural precedent — and it is mid-flight

| PR | Status | What it does |
|---|---|---|
| #643 | OPEN | Maxwell MMU v1 2-level 40-bit page tables, BAR1 USERD, `_nv028300rm` RAMFC, 8-byte FIFO runlists/CCSR/TSG preemption |
| #645 | OPEN | GM107 netlist extraction `0x1147e08`, non-secure FECS/GPCCS boot, `OBJFIFO::StateLoad`/`OBJGR::StateLoad`, golden GR context |
| #611 | closed | `PRI_FIFO_EMPTY` wait polarity |
| #617 | merged | Maxwell per-FBPA VRAM sizing |
| #1045 | merged | GM107 copy-engine enable order |
| #856 | draft | (CUDA context completion) |

**#643 already references Kepler explicitly:** it advertises and accepts
`0xa16f` (`KEPLER_CHANNEL_GPFIFO_B`) on Maxwell 1, matching stock 580. So
Kepler-era class IDs are already partly known to the codebase.

The README's support matrix has Maxwell 1 (`GM107`–`GM108`) at **50% bring-up**
for both Core and CUDA, with Graphics and Display blank.

### The GTX 750 Ti result is the proof of concept for your exact goal

PR #1125 (merged) records a **GeForce GTX 750 Ti (`GM107`, `10de:1380`)** where:

- After **stock R580.178.04 prepared the card first**, the first `nvidia_rs`
  load passed a 64-word CUDA smoke test.
- **llama.cpp ran MiniCPM5-1B Q4_K_M with all 25 layers on CUDA**, at
  104.25 tokens/s prompt and 9.79 tokens/s generation.
- **Separate native-POST builds without stock preparation complete POST, then
  stall in CUDA context creation** (tracked in #245).

So on consumer Maxwell the project has already achieved "llama.cpp on the GPU"
with a consumer card — but only after the proprietary driver primes the card.
**That priming dependency is the blocker to solve**, and it is the same blocker
for Kepler.

### Related field reports, all consumer/legacy silicon

| Issue | Card | State |
|---|---|---|
| #1043 | GTX 750 (`GM107`, `10de:1381`) | stages 0–9, full 2 GiB VRAM, live hwmon/clocks, `nvidia-smi` OK; `cuInit=0` but `cuCtxCreate_v2` → 999 |
| #245 | Tesla M10 (4x `GM107`) | binds after a product-table row; legacy stages 1–3 + `nvidia-smi` work; `cuInit` 100 at `CE_GET_ALL_CAPS` (control `0x20802a0a` → `0x56`); 39 comments, `needs volunteer` |
| #84 | GTX 960 (`GM206`) | bring-up runs, two verified one-line fixes; enumeration walls: STATUS_CODE stub, GV100-only control bodies, missing FECS/GPCCS netlist boot |
| #1183 | GM107 | GPC PLL transition accepts more entry states than #798's preflight |
| #1201 / #1222 | GM107 / Tesla M10 | clock PLL entry state and board-profile evidence |

Issue #245's finding 2 is the clearest statement of the architectural gap:

> `CE_GET_ALL_CAPS` stops `cuInit` on GM107. The `CMD_CE_ALL_CAPS` arm answers
> only when `facts.ce` is `CeState::Loaded`, which comes from the GV100 PCE-LCE
> attach registers. On GM107 it stays `Unknown`, the control returns `0x56`.

That is a **GV100-specific implementation leaking into the shared path**, and
it is exactly the class of problem a Kepler HAL would have to avoid repeating.

## Demand for Kepler, from issue #5

Real interest, with **people offering test hardware**:

- `ZK-Andy`: GK104M (GeForce GTX 675MX, `10de:11a7`) in a 2012 laptop; R470 no
  longer builds on current kernels; "the practical choice is nouveau + NVK with
  manual pstate selection. Even basic bring-up and compute would keep this
  generation usable. I can test on this card if a Kepler HAL gets started."
- `BrainSlugs83`: two Tesla K80s (24 GB), willing to send one over.
- `softcookiepp`: "tons of old NVIDIA Tesla K80s out there that, while slow
  compared to modern GPUs, are still magnitudes faster than CPUs."
- `banzr`: several GK106 and GK107 cards.
- `appleeimac`: K1000M, willing to help test.
- `f1ac0`: "Nouveau is great for support, but it leaves performance on the table."
- `spotuser`: older Apple iMacs (2011, self-upgraded MXM cards).

This matches the argument in this investigation: **nouveau/NVK is correct but
leaves performance on the table**, and the 470 proprietary driver is fast but
wrong (it drops Vulkan compute dispatches — see
`KEPLER_VULKAN_ROOTCAUSE.md`).

## What a Kepler target would actually require

The maintainer's reason for excluding Kepler is specific: *"an older pre-Maxwell
MMU/FIFO/PMU register set"*. Concretely, against the current codebase:

1. **A new parity oracle.** The whole project is built against the `580.178.04`
   `nv-kernel.o_binary`, which contains **no Kepler support at all**. A Kepler
   target needs the **470.256.02** module as its oracle — a different release
   vintage, with its own RM class database, control table and per-chip HAL
   slots. That is a second oracle alongside 580, not a variant of it.
   - The 470 module is REA-able: unstripped, 38,640 `_nv*rm` symbols, parses
     cleanly under REA (`analysis/closed-driver-470/`).
   - 2,180 of this repo's 4,542 known 580 RM class names also exist in 470, so
     the class-id knowledge transfers substantially; the delta is the
     Kepler-era surface.
2. **A legacy-RM profile family.** The 470 module has **no GMCAPI/GSP-RM** (zero
   `gmcapi` symbols), so it is the old pre-GSP Resource Manager. The existing
   `v615_71_09`/`v620_85_02`/`v621_73_03` profiles are all GSP-RM and cannot be
   reused. Kepler needs an `Abi::R470`-style legacy-RM variant.
3. **The pre-Maxwell MMU/FIFO/PMU register set.** Maxwell's MMU v1 work (#643)
   is `arch 0x110`/`0x120`. Kepler (`GK10x`) is a different, older generation:
   its own page-table encoding, FIFO runlist format, channel/CCSR layout and
   PMU/ACR plan. #643 already carries the `KEPLER_CHANNEL_GPFIFO_B` class ID
   (`0xa16f`), so some of this is known, but the register-level work is new.
4. **Native POST.** The GTX 750 Ti result shows consumer cards complete POST
   natively but **stall in CUDA context creation** without stock preparation.
   Kepler will have the same or a worse version of this problem, and solving it
   is the difference between "a driver that needs the blob once to prime
   itself" and "a driver that owns the card".

## What the 470 oracle has since established (2026-12-11)

Points 1 and 3 above have now been measured rather than assumed. The 470 and
580 drivers support **the same silicon** for Maxwell GM20x, Pascal GP10x and
Volta GV10x, which makes the two drivers directly comparable: a controlled
experiment on identical hardware.

**The class-ID namespace is stable across driver generations.** An RM class ID
is 16 bits: the low byte is the engine role (`0x6f` channel, `0x97` 3D,
`0xb5` DMA copy, `0xc0` compute) and the high byte is the chip instance, not a
driver-generation tag. The 470 kernel module's class IDs for the shared
architectures are **identical** to the 580 table already in
`src/nvidia/src/gpu/chip_arch.rs`:

| Architecture | 470 kernel module | 580 (this repo) |
|---|---|---|
| Maxwell | `0xb0c0` / `0xb097` / `0xb06f` / `0xb0b5` | same |
| Pascal | `0xc0c0` / `0xc097` / `0xc06f` / `0xc0b5` | same |
| Volta | `0xc3c0` / `0xc397` / `0xc36f` / `0xc3b5` | same |

That gives Kepler's class IDs, confirmed independently by the 470 kernel
module, the 470 UVM module's `host_table`/`ce_table`, and the UVM's own symbol
names:

| Role | Kepler class ID | Independent sources |
|---|---|---|
| compute | `0xa0c0` | `_nv020953rm`, `_nv025566rm`, `_nv038176rm` |
| 3D | `0xa097` | `_nv011384rm`, `_nv023851rm`, `_nv038176rm` |
| channel | `0xa06f` (GPFIFO A), `0xa16f` (GPFIFO B) | UVM `host_table`, `uvm_hal_kepler_host_wait_for_idle_a06f` |
| DMA copy | `0xa0b5` | UVM `ce_table`, `_nv008841rm`, `_nv020953rm` |
| display | `0x9170` | `_nv028841rm`'s table at `0x1ed8664` |
| NVDEC / NVENC | `0xa0b0` / `0xa0b7` | `_nv011384rm`, `_nv031254rm` |

So #643's `KEPLER_CHANNEL_GPFIFO_B` (`0xa16f`) is confirmed as a **Kepler**
class after all, not merely a Maxwell one that inherited it.

**Kepler is decoded from `PMC_BOOT_0`, not `PMC_BOOT_42`.** The 470 module has
no reference to `PMC_BOOT_42` at all. Its per-architecture HAL dispatch table
(`_nv036857rm` stores one entry point per architecture at `base + 0x100`,
`+0x110`, ... `+0x180`, with the displacement *being* the architecture value)
gives the driver's own ladder:

| `PMC_BOOT_0` architecture | HAL entry point |
|---|---|
| **`0x100`** (Kepler) | **`_nv036406rm`** |
| `0x110` (Maxwell1) | `_nv036356rm` |
| `0x120` (Maxwell2) | `_nv036427rm` |
| `0x130` (Pascal) | `_nv036383rm` |
| `0x140` / `0x150` (Volta) | `_nv036593rm` / `_nv036574rm` |
| `0x160` (Turing) | `_nv036622rm` |
| `0x170` (Ampere) | `_nv036481rm` |
| `0x180` (Ada) | `_nv036522rm` |

That matters because the repository's admission gate
(`hardware::chip_dispatch`) selects a chip tuple with `boot42 != 0`, so a
Kepler card **cannot be admitted by the current code** and needs a boot0-based
admission path before anything else can work. The `CHIPS` table is a
hash-pinned fixture recovered from the 580 original, so this is a deliberate
change to the gate rather than an extra row.

**Kepler's MMU is its own format**, not Maxwell's MMU v1: 8-byte entries,
1 level, 64 KiB and 128 KiB big pages (10 and 14 index bits), and a 40-bit VA
(`num_va_bits_kepler` = 0x28). It is carried in the code as
`MmuFormat::Ver0`.

**The 470 HAL is name-based.** The 42 per-chip HAL bodies are named with
*string literals* (`busCreateFbSegment_GK104`), not ELF symbols — the module
has 40,085 text symbols and none of them carries a `GK104` suffix. The
generic RM code matches the names at runtime. That is a structural difference
from the 580 driver, where a chip's HAL is a vtable, and it changes how a
Kepler HAL has to be built.

**The 580 firmware route does not exist in the 470 line.** In the 580 driver
the falcon microcode travels inside the kernel object, and this repository
recovers it with `tools/extract_gv100_firmware.py` and loads it with
`request_firmware`. Measured on the 470 line:

- the 470 module's `.modinfo` declares exactly one firmware,
  `nvidia/470.256.02/gsp.bin`, and **no** per-chip `.fw` entries;
- the firmware directory on the target holds **only** `gsp.bin`;
- `gsp.bin` is an ELF64 RISC-V GSP-RP0 image whose per-chip sections cover
  Turing and Ampere only — **there is no Kepler section**;
- the 470 kernel module carries **no** firmware payload at all (no zlib
  stream decodes in its data, and there is no 580-style descriptor table);
- instead it exports the userspace interface `nv_put_firmware` /
  `nv_get_firmware` / `nv_firmware_path`.

So a Kepler target's falcon microcode has to come from the **userspace**
driver package, not from the kernel object. That is the same "the driver
needs NVIDIA's blob to prime itself" dependency that #1125's GTX 750 Ti
result shows on Maxwell, arriving through a different channel.

The full derivation, with the Ghidra scripts and the raw evidence, is in
`analysis/closed-driver-470/KEPLER_FACTS.md`.

## Recommendation

1. **Ask the maintainer first, on issue #5.** The issue explicitly says the
   project will "coordinate if contributors with Kepler hardware want to tackle a
   Kepler HAL". That is the sanctioned route, and the demand (K80s, GK104M,
   GK106/107, K1000M) is already visible there. A Kepler target that does not
   have maintainer alignment is likely to be a large unreviewed effort.
2. **Propose Kepler against the Maxwell work, not against 580.** The relevant
   precedent is GM107: #643 (MMU v1, FIFO, runlists) and #645 (netlist, FECS,
   golden context). Kepler is the generation *before* Maxwell, so it should
   reuse the same pre-GSP scaffolding (`legacy_hal.rs`, `chip_arch.rs`,
   `rmapi_node.c`, `va_space.rs`) with its own register set and its own
   `0x1147e08`-style netlist descriptor from the 470 module.
3. **Volunteer the hardware and the oracle.** This investigation already has:
   - a GTX 770 (`GK104`, `10de:1184`) on `192.168.4.5` as a live test card,
   - the 470.256.02 module extracted and REA-parsed,
   - a measured characterisation of the proprietary driver's defects
     (dispatch drop, timeline-semaphore failure, 2 s timeout, close-path
     deadlock) that a clean-room implementation must not inherit,
   - a working AMD fallback (RADV Kaveri, Vulkan 1.3) so the card can stay in
     production use while the Kepler work proceeds.
4. **Do not wait for Kepler to run ZONOS3.** The AMD Kaveri is faster and
   correct today (`ZONOS3_DEVICE_SELECTION.md`).

## What was checked and found empty

- **`gh search issues` works; it only fails with the repository's former name.**
  The repository was renamed `QuixiAI/nvdriver` -> `nvdriver/nvdriver`, and
  `gh search issues --repo QuixiAI/nvdriver` reports "resources do not exist or
  you do not have permission" because the old name no longer resolves. The
  same query with `--repo nvdriver/nvdriver` works and returns the same
  issues. Use the canonical name.
- **No PR or branch mentions Kepler.** All 100 open/recent PRs are Maxwell,
  Volta, Pascal, Turing, Ampere, Ada, Blackwell, Tegra or tooling.
- No branch exists for Kepler. New remote branches since the last fetch:
  `dma/retention-limit`, `docs/milestones-for-targets`.
- The only Kepler-related item in the codebase is `0xa16f`
  (`KEPLER_CHANNEL_GPFIFO_B`) in #643, used for Maxwell 1.
