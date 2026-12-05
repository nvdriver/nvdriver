# GP100 VFIO DEVINIT owner lifecycle

The opt-in GP100 PCI driver uses this lifecycle for private DEVINIT. The C
adapter supplies the exclusive BAR0 lease, complete PROM reads, physical status
reads, and the Falcon transport. Its `gp100_cold_devinit` sysfs entry accepts
`inspect` and `run-once`; the bridge supplies the Rust token. The lifecycle
has no DMA API or owner swap.

The firmware sequence is the existing `gp100_cold_devinit` implementation of
Linux v6.8 Nouveau `drivers/gpu/drm/nouveau/nvkm/subdev/devinit/gm200.c`:
`pmu_code`, `pmu_data`, `pmu_args`, `pmu_exec`, `pmu_load`, DEVINIT and PRE_OS.
The register adapter follows `nvkm/falcon/gm200.c`, GP100's
`nvkm/subdev/mc/gp100.c` selection of `gk104_mc_reset`, and the PMU reset mask
from `nvkm/subdev/mc/gk104.c`.  It does not use the GP104 board reset path.

Before a write, the lifecycle requires the exact 10de:15f8 / 10de:118f
identity, a live unchanged owner, no DMA, two complete PROM acquisitions, the
known PROM digest, successful GP100 parser validation, two identical physical
samples, BOOT0 0x130000a1, POST clear and CSTATUS zero.  The Linux adapter computes the digest with kernel `sha256()` over the same
saved ROM.

`inspect` is releasable and never consumes the attempt.  `run_once` accepts
only the exact opt-in token.  It can follow `Inspected`, but repeats the whole
preflight.  Immediately before the first potentially successful register
write, state becomes `Consumed`.  Every later error becomes `Quarantined`, and
the API supplies no owner release from `Consumed`, `Quarantined` or
`CompleteHeld`.

Completion records two identical post-firmware physical samples.  Raw POST is
reported separately from CSTATUS.  CSTATUS 0x209 is the measured stock VFIO
CUDA checkpoint on this P100; any other non-sentinel value remains a concrete
`CompleteHeld` result with `memory_ready=false`. The Linux sysfs write returns
`-EUCLEAN` when this checkpoint does not match. This does not admit runtime,
VRAM, DMA, ACR, FECS or CUDA.

The private result alone does not establish physical GP100 IMEMC/DMEMC
auto-increment semantics and the effects of functional DMEM data reads.  PIO
uploads do not read IMEMD/DMEMD back merely to manufacture verification; the
only DMEMD reads retained by the Nouveau sequencer are functional reads needed
to locate DEVINIT tables and scripts.
