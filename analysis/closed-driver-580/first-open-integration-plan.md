# First-open integration plan: from the direct path to the original's sequence

Scope: a GV100 (Tesla V100, chip HAL 0x23, RM HAL 2), driver 580.178.04. Goal (priority 2 of
`GOAL.txt`): production first open executes the original's sequence over a real engine set, so
that `direct_bringup` (`kernel/adapter_start.rs`, module parameter `bringup=<n>`) can be deleted.

Evidence labels as in `BRIEF.md`: **[A]** instructions read, **[D]** decompiler only, **[S]** public
source, **[T]** physical transcript, **[E]** emulation oracle in the repo, **[I]** inference.
Sources: `first-open-spine.md`/`.json` (child table, order table, stage slots, `_nv000790rm` steps),
`reports/gv100-hal-stub-bodies.json`, the module headers under `src/nvidia/src`, and the new oracle
`target/gpu-stage/original-engine-dispatch.txt` (`tools/check_gpu_engine_dispatch_binary.py`,
**[E]**), which runs the original passes over the engine objects the original constructs.

Status of this document: sections 1 and 2 describe what exists after step 1 (implemented and
checked, `reports/first-open-integration-step1-validation.json`). Sections 3 to 5 are a plan: a
judgement about order and cost, not evidence.

## 0. Where production first open stands

| Piece | State |
|---|---|
| `rm_init_adapter` shell, API lock, thread state | `kernel/adapter_start.rs` [E] |
| Stage wrappers `_nv031503rm`, `_nv031501rm`, `_nv031502rm` | `gpu/stage.rs` [E]; production runs `stage::pre_init` |
| PF PreInit `_nv031221rm`, base PreInit `_nv031220rm` | `gpu/pf.rs`, `gpu/base_pre_init.rs` [E]; not reached: no engine objects |
| Base Init / Load / PostLoad | `gpu/bringup.rs`, `gpu/base_load.rs`, `gpu/base_post_load.rs` [E]; not reached |
| Engine set, per-engine dispatch (`_nv026850rm`, `_nv026844rm`, list walks) | **new in step 1**: `gpu/engine_set.rs`, tables `gpu/engine_set_tables.rs` [E] |
| First engines as callbacks | **new in step 1**: `gpu/engine_bodies.rs` (15 bodies of OBJMC, KernelMc, Intr, OBJTMR, OBJBUS) |
| Kernel owner of the set, pass services, pre-stage steps, shutdown | missing (steps 2 to 4 below) |
| Direct path | `direct_bringup`, levels 1 to 9; levels 1 to 7 ran on `0000:b3:00.0` |

## 1. Data model (step 1, implemented in core; the kernel owner is step 2)

### 1.1 Tables (data, generated)

`gpu/engine_set_tables.rs` is written by `tools/gen_engine_set_tables.py` from
`first-open-spine.json` (`--check` verifies the checked-in file):

| Table | Content | Origin |
|---|---|---|
| `CLASSES` (95) | per child field of the GPU object: offset, pointer fields, class id, name, early/late creation, GV100 instance count, and the 14 stage slots as `Option<Binding { wrapper, body, hal_slot }>` (symbol numbers) | `_nv030241rm` call sites [A]; children-present table `_nv030452rm` [A]; class blocks [A] |
| `ORDER` (100) | class id and list flags (1 init, 2 load, 4 unload, 8 destroy) | `.rodata+0x4c60ee0` [A] |

Six slot bodies of the JSON are replaced by the generator's `CORRECTIONS`, each a value the
constructed object holds in the oracle [E]: Pmu ConstructEngine `_nv051982rm`, PreInitLocked
`_nv052516rm`, Unload `_nv052517rm`, StateDestroy `_nv004598rm` (the dossier read the base class
block; the engine object is a derived allocation), and OBJDPAUX InitLocked `_nv026428rm`,
StateDestroy `_nv026423rm` (the dossier's own correction of 2026-11-19, not carried into its JSON).
After that all 300 non-default slots of the 60 constructed engine classes equal the oracle
(`tables_equal_the_constructed_objects`).

### 1.2 Engine set (`gpu/engine_set.rs`)

| Item | Representation | Original |
|---|---|---|
| Descriptor | `u32` = class id << 8 \| instance | engine state +0x4c [E] |
| Four lists, one count | `EngineSet::list(List::{Init, Load, Unload, Destroy})`, built by `EngineSet::build` from `ORDER` and the instance counts: forward for init and load, the table and the instances backwards for unload and destroy | `_nv030646rm`, GPU+da0/+db0/+db8/+da8, count GPU+dc0; equal to the constructed GPU's four lists, 81 entries [E] |
| Engine object exists | `EngineState::Constructed` | `_nv030522rm` returns non-null |
| **Engine absent** | `EngineState::Absent(Absence)`; the walk skips the descriptor exactly as the original skips a null object. `NotConstructed`: the original's creation left no object. `Omitted`: this driver does not construct it yet (the original would). `Missing`: destroyed by the PreInit sweep. `PreInitNotSupported`: destroyed after its PreInit returned 0x56. `EngineSet::omitted()` counts the second kind: while it is non-zero no stage over the set may be reported as the original's stage | `_nv030269rm`, sweep and `missing_engine` of `_nv031220rm` [E] |
| Removal from the lists | `EngineSet::delete`: the descriptor becomes `TOMBSTONE` (0xb33b1500) in all four lists | list part of `_nv030262rm` [D], final lists [E] |
| Stage slot | `Slot` (14 values, table offset 0x30 + 8·index) | OBJENGSTATE table [A] |
| Default slot | `Binding` is `None`: the dispatcher returns status 0 without a provider, which is what the original's default bodies `_nv026848rm`, `_nv026849rm`, `_nv026842rm`, `_nv026843rm`, `_nv026851rm`, `_nv026845rm`, `_nv026846rm`, `_nv026852rm`, `_nv026853rm`, `_nv026847rm` return [E: executed]. The default IsPresent `_nv026838rm` is not a constant: it returns GPU+128 (`_nv030195rm` on GV100) of the descriptor, so it goes to the provider (`Bodies::gpu_slot_128`) | [E], [D] for `_nv026838rm` |
| **Callback not implemented** | the provider (`Bodies::call`, `is_present`, `gpu_slot_128`) returns an outer `Err`; `Dispatcher` stores the `Callback { descriptor, slot, binding }` in `unavailable` (first one wins) and returns the `Err`, which every pass treats as "stop, no status" (`stage.rs`: no init status is recorded). Nothing converts it to a status | design; `a_missing_body_is_named_and_is_not_a_status` |
| Per-engine dispatch | `Dispatcher::pre_init` and `::init`: Unlocked slot with the GPUs lock released when it is not the default, then the Locked slot; a non-zero Unlocked status, or else a failed re-acquisition, returns without the Locked call; without the lock: log, assert line 0xc6 / 0xf6, status 0x2f | `_nv026850rm` [A] (REA Ghidra listing, evidence `ev_75f97ea7…`: owner test, compare of slot +0x48 with the default, release, call, acquire with 0x400000, Unlocked status first, then the acquire status, then the tail jump through +0x40), `_nv026844rm` [D] same shape; both [E] in 13 cases. The failed re-acquisition branch is [A]/[D] only |
| PreLoad / Load / PostLoad | `Dispatcher::stage(descriptor, Slot::…, flags)` from the passes' `engine_pre_load`, `engine_load`, `engine_post_load` | table +60/+68/+70 [E] |

Not in the set: the class database half of `_nv030262rm` (`_nv030260rm`; owner: `rmapi/providers/class_db.rs`),
the multi-GPU parent lookup `_nv030522rm` performs for the two FIFO classes, and byte +0x48 of an
engine (the sweep destroys an engine that has it set without asking IsPresent; it is 0 for every
engine of the constructed GV100 [E], so the pass service answers false).

### 1.3 Engine state structs that exist in core (inventory)

One struct per engine object will hold these; `gpu/engine_bodies.rs::States` is the first five.

| Engine | State / Inputs struct | Module | Filled by |
|---|---|---|---|
| OBJMC | `mc_init::State` (OBJMC+1b8..+1c7, GPU+98d/+99c/+99e), `mc_load::Inputs`, `mc_reset::{Inputs, State}` | `gpu/mc_init.rs`, `mc_load.rs`, `mc_reset.rs` | registry, GPU bytes |
| KernelMc | `kernel_mc::State` (+108, +10c) | `gpu/kernel_mc.rs` | InitLocked |
| Intr | `intr_init::State` (+3f0.., +1518.., GPU+dec), service table 0x10c8 bytes, `intr_table::State` | `gpu/intr_init.rs`, `intr_table.rs` | construct, PreInit, Init |
| OBJTMR | `timer::State`, `timer::init::{InitState, Selection}`, `timer::alarm::State`, `timer::interrupt::State` | `gpu/timer.rs`, `gpu/timer/*.rs` | construct, InitLocked |
| OBJBUS | `bus_stage::State` (+460.., +5e4.., +664, +668, GPU+4dd8) | `gpu/bus_stage.rs` | construct, PreInit |
| KernelBus | `bar2_setup::{Inputs, Plan}`; placement `placement::{Inputs, Placement}` | `mmu/bar2_setup.rs`, `mmu/placement.rs` | registers, heap model |
| MemorySystem | `nvdec_hs_run::{Inputs, Prepared}`, `memsys_zbc::Tables` | `gpu/nvdec_hs_run.rs`, `memsys_zbc.rs` | registers, container |
| KernelGmmu | `gmmu_fault_buffer_size::Inputs` | `gpu/gmmu_fault_buffer_size.rs` | registers |
| Graphics | `gr_init::{Prepared, Environment}`, `gr_load_sequence::Inputs`, `gr_unload::Inputs`, `clock_gating::Inputs`, `gr_fecs_start::{Inputs, State}` | `gpu/gr_*.rs`, `clock_gating.rs` | InitLocked, netlist |
| OBJLSFM | mask (OBJLSFM+198) producers | `gpu/lsfm_mask.rs`, `wpr_blob.rs`, `lsf_entry.rs` | registry, fuse |
| OBJACR | `acr_inputs`, `acr_load` state, `acr_unload::Inputs`, `acr_wpr_region` | `gpu/acr_*.rs` | container, placement |
| Pmu | `pmu_ls_start::Inputs`, `pmu_unload::Inputs`, `pmu_level`, queue state of `pmu_fbq` | `gpu/pmu_*.rs` | container, placement |
| OBJSEC2 / FECS / GPCCS | `falcon_ls_start::Environment` | `gpu/falcon_ls_start.rs` | LSFM, PMU transport |
| OBJFIFO | `fifo::load::{Inputs, State}`, `fifo::reset::State` | `fifo/load.rs`, `fifo/reset.rs` | engine table |
| GPU object (passes) | `stage::Sanity`, `pf::State`, `base_pre_init::State`, `base_load::State`, `base_post_load::State` | `gpu/stage.rs`, `pf.rs`, `base_*.rs` | retained GPU image |

### 1.4 Dispatch order (data-driven, oracle-checked)

The passes take the order from the set, never from code: PreInit and Init walk `List::Init`,
PreLoad, Load and PostLoad walk `List::Load`, unload and destroy walk their own lists. On the GPU
the original constructs in emulation the first open reaches **189** non-default stage callbacks
(PreInit 3 unlocked + 26 locked, Init 23 + 53, PreLoad 13, Load 49, PostLoad 22) after 13
non-default IsPresent calls; the Rust passes over the dispatcher produce the same sequence, lock
state and statuses in all 13 oracle cases (1,664 callbacks), and the same final lists.

**Construction caveat [E vs live].** In the emulation KernelNvlink, OBJDISP and OBJHDA have no
object after `gpumgrAttachGpu` and KernelDisplay is destroyed by the sweep (GPU+128 answers no).
The live capture behind `reports/gpu-stage-engine-worklist.json` has 78 engines, with
KernelNvlink present. So on a physical V100 the first open also reaches KernelNvlink PreInitLocked,
Load and PostLoad (192 callbacks). Why its constructor leaves no object in the emulation
(fixture answers of the open layer, or registers read at attach) is not established; the engine set
takes construction as an input, so either outcome is representable.

## 2. Every stage callback of the GV100 first open, in dispatch order

One row per (class, slot); a class with several instances is dispatched once per instance at the
listed positions (positions are those of the 81-entry lists before removals). "verified Rust body":
**yes** = a core function reproduces the GV100 body against an instruction oracle; **part** = a
core function reproduces a named part of it; **no** = nothing. "direct level" = the `bringup`
level that runs it today. Wrapper and body are from `engine_set_tables.rs` (equal to the oracle
for every constructed class [E]); OBJDISP, KernelDisplay, OBJHDA and KernelNvlink rows are from
the dossier only [A].

| # | pass | list pos | engine | slot | wrapper | GV100 body | verified Rust body | oracle report (reports/) | direct level | missing |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | PreInit | 0 | OBJVBIOS | PreInitLocked | `_nv004494rm` | `_nv060193rm` | no | - | - | body |
| 2 | PreInit | 1 | OBJBIF | PreInitLocked | `_nv004045rm` | `_nv017796rm` | no | - | - | body |
| 3 | PreInit | 5 | Pmgr | PreInitLocked | `_nv004559rm` | `_nv051784rm` | no | - | - | body |
| 4 | PreInit | 7 | OBJMC | PreInitUnlocked | `_nv004310rm` | `_nv043631rm` | yes: gpu/mc_init.rs | gpu-mc-init-validation.json | - | kernel providers and engine state |
| 5 | PreInit | 11 | Intr | PreInitLocked | `_nv003739rm` | `_nv037777rm` | yes: gpu/intr_init.rs (table builder `_nv037657rm` is a service: gpu/intr_table.rs) | gpu-intr-init-validation.json | - | kernel providers and engine state |
| 6 | PreInit | 12 | OBJTMR | PreInitLocked | `_nv004480rm` | `_nv059666rm` | no | - | - | body |
| 7 | PreInit | 16 | MemorySystem | PreInitUnlocked | `_nv003982rm` | `_nv045897rm` | no | - | - | body |
| 8 | PreInit | 16 | MemorySystem | PreInitLocked | `_nv003981rm` | `_nv045895rm` (HAL +0x10d0) | no | - | - | body |
| 9 | PreInit | 17 | KernelMemorySystem | PreInitLocked | `_nv003878rm` | `_nv041691rm` | no | - | - | body |
| 10 | PreInit | 18 | MemoryManager | PreInitLocked | `_nv003956rm` | `_nv044123rm` | no | - | - | body |
| 11 | PreInit | 19 | Nvlink | PreInitLocked | `_nv004028rm` | `_nv047702rm` | no | - | - | body |
| 12 | PreInit | 20 | KernelNvlink | PreInitLocked | `_nv003887rm` | `_nv042087rm` | no | - | - | body |
| 13 | PreInit | 24 | OBJBUS | PreInitLocked | `_nv004083rm` | `_nv018656rm` | yes: gpu/bus_stage.rs | gpu-bus-stage-validation.json | 7 runs its geometry query only | kernel providers and engine state |
| 14 | PreInit | 25 | KernelBus | PreInitLocked | `_nv003768rm` | `_nv039599rm` | no | - | - | body |
| 15 | PreInit | 28 | OBJDISP | PreInitLocked | `_nv004132rm` | `_nv004132rm` | - | - | - | removed by the sweep on a V100 (display fuse); never dispatched |
| 16 | PreInit | 29 | KernelDisplay | PreInitLocked | `_nv003809rm` | `_nv040175rm` | - | - | - | removed by the sweep on a V100 (display fuse); never dispatched |
| 17 | PreInit | 36 | Graphics | PreInitLocked | `_nv003645rm` | `_nv033667rm` | part: gpu/clock_gating.rs + clock_gating_providers.rs (callee `_nv033505rm` only) | gpu-clock-gating-validation.json | - | the rest of the body; kernel providers |
| 18 | PreInit | 38 | OBJLSFM | PreInitLocked | `_nv004304rm` | `_nv043239rm` | part: gpu/lsfm_mask.rs (the mask at OBJLSFM+198) | gpu-lsfm-mask-validation.json | 5 uses the mask | the rest of the body; kernel providers |
| 19 | PreInit | 39 | OBJACR | PreInitLocked | `_nv004038rm` | `_nv016961rm` | no | - | - | body |
| 20 | PreInit | 40 | OBJINFOROM | PreInitLocked | `_nv004289rm` | `_nv037356rm` | no | - | - | body |
| 21 | PreInit | 41 | Pmu | PreInitLocked | `_nv004671rm` | `_nv052516rm` | no | - | - | body |
| 22 | PreInit | 43 | Lpwr | PreInitLocked | `_nv003924rm` | `_nv043154rm` | no | - | - | body |
| 23 | PreInit | 48 | OBJCIPHER | PreInitUnlocked | `_nv004106rm` | `_nv019420rm` | no | - | - | body |
| 24 | PreInit | 49-57 | OBJCE[0..8] | PreInitLocked | `_nv004094rm` | `_nv019109rm` | no | - | - | body |
| 25 | Init | 1 | OBJBIF | InitLocked | `_nv004042rm` | `_nv017792rm` | no | - | - | body |
| 26 | Init | 2 | KernelBif | InitLocked | `_nv003758rm` | `_nv039251rm` | no | - | - | body |
| 27 | Init | 3 | NvDebugDump | InitLocked | `_nv004022rm` | `_nv046909rm` | no | - | - | body |
| 28 | Init | 4 | ClockManager | InitUnlocked | `_nv003460rm` | `_nv021153rm` | no | - | - | body |
| 29 | Init | 4 | ClockManager | InitLocked | `_nv003459rm` | `_nv021152rm` | no | - | - | body |
| 30 | Init | 5 | Pmgr | InitLocked | `_nv004557rm` | `_nv051782rm` | no | - | - | body |
| 31 | Init | 6 | OBJVOLT | InitLocked | `_nv004501rm` | `_nv060807rm` | no | - | - | body |
| 32 | Init | 7 | OBJMC | InitUnlocked | `_nv004308rm` | `_nv043629rm` | yes: gpu/mc_init.rs | gpu-mc-init-validation.json | - | kernel providers and engine state |
| 33 | Init | 7 | OBJMC | InitLocked | `_nv004307rm` | `_nv043628rm` | yes: gpu/mc_init.rs | gpu-mc-init-validation.json | - | kernel providers and engine state |
| 34 | Init | 8 | KernelMc | InitLocked | `_nv003871rm` | `_nv041564rm` | yes: gpu/kernel_mc.rs | gpu-kernel-mc-validation.json | - | kernel providers and engine state |
| 35 | Init | 11 | Intr | InitUnlocked | `_nv003737rm` | `_nv037773rm` | yes: gpu/intr_init.rs | gpu-intr-init-validation.json | - | kernel providers and engine state |
| 36 | Init | 11 | Intr | InitLocked | `_nv003736rm` | `_nv037772rm` | yes: gpu/intr_init.rs | gpu-intr-init-validation.json | - | kernel providers and engine state |
| 37 | Init | 12 | OBJTMR | InitUnlocked | `_nv004478rm` | `_nv059664rm` | no | - | - | body |
| 38 | Init | 12 | OBJTMR | InitLocked | `_nv004477rm` | `_nv059663rm` | yes: gpu/timer/init.rs | timer-init-validation.json | 2 (ran) | kernel providers and engine state |
| 39 | Init | 13 | Therm | InitLocked | `_nv004785rm` | `_nv059396rm` | no | - | - | body |
| 40 | Init | 14 | OBJHSHUBMANAGER | InitLocked | `_nv004281rm` | `_nv035792rm` | no | - | - | body |
| 41 | Init | 15 | Hshub | InitLocked | `_nv003726rm` | `_nv035860rm` | no | - | - | body |
| 42 | Init | 16 | MemorySystem | InitUnlocked | `_nv003978rm` | `_nv045883rm` | no | - | - | body |
| 43 | Init | 16 | MemorySystem | InitLocked | `_nv003977rm` | `_nv045882rm` | no | - | - | body |
| 44 | Init | 17 | KernelMemorySystem | InitLocked | `_nv003875rm` | `_nv041688rm` | no | - | - | body |
| 45 | Init | 18 | MemoryManager | InitLocked | `_nv003953rm` | `_nv044120rm` | no | - | - | body |
| 46 | Init | 21 | OBJHDACODEC | InitLocked | `_nv004259rm` | `_nv034705rm` | no | - | - | body |
| 47 | Init | 22 | OBJGMMU | InitLocked | `_nv004209rm` | `_nv029562rm` | no | - | - | body |
| 48 | Init | 23 | KernelGmmu | InitLocked | `_nv003828rm` | `_nv040957rm` | no | - | - | body |
| 49 | Init | 24 | OBJBUS | InitLocked | `_nv004080rm` | `_nv018653rm` | yes: gpu/bus_stage.rs | gpu-bus-stage-validation.json | - | kernel providers and engine state |
| 50 | Init | 25 | KernelBus | InitLocked | `_nv003764rm` | `_nv039595rm` | part: mmu/bar2_setup.rs + mmu/placement.rs (BAR2 part `_nv039592rm` only) | gpu-bar2-setup-validation.json, gpu-memory-placement-validation.json | 4 (ran) | the rest of the body; kernel providers |
| 51 | Init | 26 | OBJFBFLCN | InitUnlocked | `_nv004176rm` | `_nv027308rm` | no | - | - | body |
| 52 | Init | 26 | OBJFBFLCN | InitLocked | `_nv004175rm` | `_nv027306rm` | no | - | - | body |
| 53 | Init | 27 | VirtMemAllocator | InitLocked | `_nv004805rm` | `_nv026118rm` | no | - | - | body |
| 54 | Init | 28 | OBJDISP | InitLocked | `_nv004129rm` | `_nv024897rm` | - | - | - | removed by the sweep on a V100 (display fuse); never dispatched |
| 55 | Init | 29 | KernelDisplay | InitLocked | `_nv003807rm` | `_nv040173rm` | - | - | - | removed by the sweep on a V100 (display fuse); never dispatched |
| 56 | Init | 30 | OBJHDA | InitLocked | `_nv004268rm` | `_nv034649rm` | - | - | - | removed by the sweep on a V100 (display fuse); never dispatched |
| 57 | Init | 31 | Fan | InitLocked | `_nv003565rm` | `_nv027162rm` | no | - | - | body |
| 58 | Init | 32 | GraphicsManager | InitLocked | `_nv003637rm` | `_nv034082rm` | no | - | - | body |
| 59 | Init | 33 | MIGManager | InitLocked | `_nv003933rm` | `_nv046207rm` | no | - | - | body |
| 60 | Init | 34 | KernelMIGManager | InitLocked | `_nv003869rm` | `_nv041881rm` | no | - | - | body |
| 61 | Init | 36 | Graphics | InitLocked | `_nv003642rm` | `_nv033663rm` | part: gpu/gr_init.rs (geometry, tile map, SM ids, 0x400100; not the registrations) | gpu-graphics-init-validation.json | 7 (ran) | the rest of the body; kernel providers |
| 62 | Init | 37 | KernelGraphics | InitLocked | `_nv003845rm` | `_nv041066rm` | no | - | - | body |
| 63 | Init | 38 | OBJLSFM | InitLocked | `_nv004302rm` | `_nv043236rm` | part: gpu/wpr_blob.rs, lsf_entry.rs (region image composition) | gpu-wpr-blob-validation.json | 8 (not run) | the rest of the body; kernel providers |
| 64 | Init | 39 | OBJACR | InitLocked | `_nv004036rm` | `_nv016955rm` | yes: gpu/acr_load.rs, acr_load_bar2.rs (CPU shadow copy: declared deviation) | gpu-acr-load-validation.json | 8 (not run) | kernel providers and engine state |
| 65 | Init | 41 | Pmu | InitLocked | `_nv004585rm` | `_nv051858rm` | part: gpu/pmu_surface_size.rs, pmu_bar2.rs (surface and instance block fills) | gpu-pmu-level9-validation.json | 9 (not run) | the rest of the body; kernel providers |
| 66 | Init | 42 | KernelPmu | InitLocked | `_nv003896rm` | `_nv042134rm` | no | - | - | body |
| 67 | Init | 43 | Lpwr | InitLocked | `_nv003920rm` | `_nv043150rm` | no | - | - | body |
| 68 | Init | 44 | GCX | InitLocked | `_nv003576rm` | `_nv029250rm` | no | - | - | body |
| 69 | Init | 45 | Perf | InitLocked | `_nv004536rm` | `_nv050986rm` | no | - | - | body |
| 70 | Init | 46 | KernelPerf | InitLocked | `_nv003891rm` | `_nv042120rm` | no | - | - | body |
| 71 | Init | 47 | OBJBSP | InitUnlocked | `_nv004058rm` | `_nv018407rm` | no | - | - | body |
| 72 | Init | 47 | OBJBSP | InitLocked | `_nv004057rm` | `_nv018405rm` | no | - | - | body |
| 73 | Init | 49-57 | OBJCE[0..8] | InitUnlocked | `_nv004092rm` | `_nv019107rm` | no | - | - | body |
| 74 | Init | 58-66 | KernelCE[0..8] | InitLocked | `_nv003775rm` | `_nv039835rm` | no | - | - | body |
| 75 | Init | 67-69 | OBJMSENC[0..2] | InitUnlocked | `_nv004318rm` | `_nv046438rm` | no | - | - | body |
| 76 | Init | 67-69 | OBJMSENC[0..2] | InitLocked | `_nv004317rm` | `_nv046437rm` | no | - | - | body |
| 77 | Init | 70 | OBJSEC2 | InitUnlocked | `_nv004436rm` | `_nv055926rm` | no | - | - | body |
| 78 | Init | 71 | KernelFifo | InitLocked | `_nv003818rm` | `_nv040424rm` | no | - | - | body |
| 79 | Init | 72 | OBJFIFO | InitLocked | `_nv004196rm` | `_nv028307rm` | no | - | - | body |
| 80 | Init | 73 | OBJDPAUX | InitLocked | `_nv004146rm` | `_nv026428rm` (HAL +0x320) | no | - | - | body |
| 81 | Init | 74 | OBJUVM | InitUnlocked | `_nv004489rm` | `_nv059806rm` | no | - | - | body |
| 82 | Init | 77 | KernelHwpm | InitUnlocked | `_nv003866rm` | `_nv041551rm` | no | - | - | body |
| 83 | Init | 78 | OBJHWPM | InitUnlocked | `_nv004283rm` | `_nv036573rm` | no | - | - | body |
| 84 | PreLoad | 17 | KernelMemorySystem | PreLoad | `_nv003879rm` | `_nv041692rm` | no | - | - | body |
| 85 | PreLoad | 25 | KernelBus | PreLoad | `_nv003769rm` | `_nv039600rm` | no | - | - | body |
| 86 | PreLoad | 31 | Lpwr | PreLoad | `_nv003925rm` | `_nv043155rm` | no | - | - | body |
| 87 | PreLoad | 32 | GCX | PreLoad | `_nv003578rm` | `_nv029252rm` | no | - | - | body |
| 88 | PreLoad | 49-57 | OBJCE[0..8] | PreLoad | `_nv004095rm` | `_nv019113rm` | no | - | - | body |
| 89 | Load | 1 | OBJBIF | Load | `_nv004043rm` | `_nv017793rm` | no | - | - | body |
| 90 | Load | 2 | KernelBif | Load | `_nv003759rm` | `_nv039252rm` | no | - | - | body |
| 91 | Load | 4 | ClockManager | Load | `_nv003461rm` | `_nv021154rm` | no | - | - | body |
| 92 | Load | 5 | Pmgr | Load | `_nv004558rm` | `_nv051783rm` | no | - | - | body |
| 93 | Load | 6 | OBJVOLT | Load | `_nv004502rm` | `_nv060810rm` | no | - | - | body |
| 94 | Load | 7 | OBJMC | Load | `_nv004309rm` | `_nv043630rm` | yes: gpu/mc_load.rs | gpu-mc-load-validation.json | 1 (ran) | kernel providers and engine state |
| 95 | Load | 8 | KernelMc | Load | `_nv003872rm` | `_nv041565rm` | yes: gpu/kernel_mc.rs | gpu-kernel-mc-validation.json | - | kernel providers and engine state |
| 96 | Load | 11 | Intr | Load | `_nv003738rm` | `_nv037775rm` (HAL +0x2f8) | yes: constant 0 (gpu/engine_bodies.rs) | gpu-intr-init-validation.json | - | kernel providers and engine state |
| 97 | Load | 12 | OBJTMR | Load | `_nv004479rm` | `_nv059665rm` | yes: gpu/timer/load.rs (not plugged in step 1: needs the timer lists of a constructed OBJTMR) | timer-state-load-validation.json | - | kernel providers and engine state |
| 98 | Load | 13 | Therm | Load | `_nv004786rm` | `_nv059397rm` | no | - | - | body |
| 99 | Load | 15 | Hshub | Load | `_nv003727rm` | `_nv035861rm` | no | - | - | body |
| 100 | Load | 16 | MemorySystem | Load | `_nv003979rm` | `_nv045893rm` | part: gpu/nvdec_hs_run.rs + nvdec_hs_inputs.rs (the NVDEC HS step `_nv045171rm` only) | gpu-nvdec-hs-run-validation.json | 5 (ran) | the rest of the body; kernel providers |
| 101 | Load | 17 | KernelMemorySystem | Load | `_nv003876rm` | `_nv041689rm` | no | - | - | body |
| 102 | Load | 18 | MemoryManager | Load | `_nv003954rm` | `_nv044121rm` | no | - | - | body |
| 103 | Load | 19 | Nvlink | Load | `_nv004025rm` | `_nv047699rm` | no | - | - | body |
| 104 | Load | 20 | KernelNvlink | Load | `_nv003884rm` | `_nv042082rm` | no | - | - | body |
| 105 | Load | 21 | OBJHDACODEC | Load | `_nv004260rm` | `_nv034708rm` (HAL +0x1f0) | no | - | - | body |
| 106 | Load | 22 | OBJGMMU | Load | `_nv004210rm` | `_nv029563rm` | no | - | - | body |
| 107 | Load | 23 | KernelGmmu | Load | `_nv003829rm` | `_nv040958rm` | no | - | - | body |
| 108 | Load | 24 | OBJBUS | Load | `_nv004081rm` | `_nv018654rm` | yes: gpu/bus_stage.rs | gpu-bus-stage-validation.json | - | kernel providers and engine state |
| 109 | Load | 25 | KernelBus | Load | `_nv003765rm` | `_nv039596rm` | no | - | - | body |
| 110 | Load | 26 | OBJLSFM | Load | `_nv004303rm` | `_nv043238rm` | no | - | - | body |
| 111 | Load | 27 | OBJACR | Load | `_nv004037rm` | `_nv016956rm` | yes: gpu/acr_load.rs | gpu-acr-load-validation.json | 8 (not run) | kernel providers and engine state |
| 112 | Load | 28 | Pmu | Load | `_nv004586rm` | `_nv051860rm` | yes: gpu/pmu_ls_start.rs, pmu_fbq.rs, pmu_irq_service.rs (no client commands: declared deviation) | gpu-pmu-ls-start-validation.json, gpu-pmu-fbq-validation.json | 9 (not run) | kernel providers and engine state |
| 113 | Load | 30 | OBJFBFLCN | Load | `_nv004177rm` | `_nv027311rm` (HAL +0x1b0) | no | - | - | body |
| 114 | Load | 31 | Lpwr | Load | `_nv003921rm` | `_nv043151rm` | no | - | - | body |
| 115 | Load | 33 | Perf | Load | `_nv004537rm` | `_nv050987rm` | no | - | - | body |
| 116 | Load | 34 | KernelPerf | Load | `_nv003892rm` | `_nv042121rm` | no | - | - | body |
| 117 | Load | 40 | Graphics | Load | `_nv003643rm` | `_nv033665rm` | yes: gpu/gr_load_sequence.rs, gr_load.rs, gr_zbc.rs, memsys_zbc.rs, gr_level.rs | gpu-graphics-load-validation.json, gpu-graphics-level-validation.json | 7 (ran) | kernel providers and engine state |
| 118 | Load | 41 | KernelGraphics | Load | `_nv003846rm` | `_nv041067rm` | no | - | - | body |
| 119 | Load | 42 | OBJINFOROM | Load | `_nv004287rm` | `_nv037346rm` (HAL +0x5f8) | no | - | - | body |
| 120 | Load | 43 | OBJBSP | Load | `_nv004059rm` | `_nv018410rm` (HAL +0x3a8) | no | - | - | body |
| 121 | Load | 45 | OBJDISP | Load | `_nv004130rm` | `_nv004130rm` | - | - | - | removed by the sweep on a V100 (display fuse); never dispatched |
| 122 | Load | 46 | KernelDisplay | Load | `_nv003808rm` | `_nv040174rm` | - | - | - | removed by the sweep on a V100 (display fuse); never dispatched |
| 123 | Load | 47 | OBJHDA | Load | `_nv004269rm` | `_nv034651rm` | - | - | - | removed by the sweep on a V100 (display fuse); never dispatched |
| 124 | Load | 48 | Fan | Load | `_nv003566rm` | `_nv027165rm` | no | - | - | body |
| 125 | Load | 58-66 | KernelCE[0..8] | Load | `_nv003776rm` | `_nv039837rm` (HAL +0x120) | no | - | - | body |
| 126 | Load | 67-69 | OBJMSENC[0..2] | Load | `_nv004319rm` | `_nv046443rm` (HAL +0x290) | no | - | - | body |
| 127 | Load | 70 | OBJSEC2 | Load | `_nv004437rm` | `_nv055933rm` (HAL +0x3f0) | yes: gpu/falcon_ls_start.rs | gpu-falcon-ls-start-validation.json | 9 (not run) | kernel providers and engine state |
| 128 | Load | 71 | KernelFifo | Load | `_nv003819rm` | `_nv040425rm` (HAL +0x100) | no | gv100-hal-stub-bodies.json | - | trivial: body is a constant leaf (0x0); needs an entry and its oracle row |
| 129 | Load | 72 | OBJFIFO | Load | `_nv004197rm` | `_nv028309rm` | yes: fifo/load.rs | gpu-fifo-load-validation.json | 6 (ran) | kernel providers and engine state |
| 130 | Load | 73 | OBJDPAUX | Load | `_nv004147rm` | `_nv026431rm` (HAL +0x328) | no | gv100-hal-stub-bodies.json | - | trivial: body is a constant leaf (0x0); needs an entry and its oracle row |
| 131 | Load | 78 | OBJHWPM | Load | `_nv004284rm` | `_nv036574rm` | no | - | - | body |
| 132 | PostLoad | 1 | OBJBIF | PostLoad | `_nv004044rm` | `_nv017795rm` (HAL +0x828) | no | - | - | body |
| 133 | PostLoad | 2 | KernelBif | PostLoad | `_nv003760rm` | `_nv039254rm` (HAL +0x100) | no | - | - | body |
| 134 | PostLoad | 16 | MemorySystem | PostLoad | `_nv003980rm` | `_nv045894rm` | no | - | - | body |
| 135 | PostLoad | 17 | KernelMemorySystem | PostLoad | `_nv003877rm` | `_nv041690rm` | no | - | - | body |
| 136 | PostLoad | 18 | MemoryManager | PostLoad | `_nv003955rm` | `_nv044122rm` | no | - | - | body |
| 137 | PostLoad | 19 | Nvlink | PostLoad | `_nv004026rm` | `_nv047700rm` | no | - | - | body |
| 138 | PostLoad | 20 | KernelNvlink | PostLoad | `_nv003885rm` | `_nv042085rm` | no | - | - | body |
| 139 | PostLoad | 22 | OBJGMMU | PostLoad | `_nv004211rm` | `_nv029564rm` | no | - | - | body |
| 140 | PostLoad | 23 | KernelGmmu | PostLoad | `_nv003830rm` | `_nv040959rm` | no | - | - | body |
| 141 | PostLoad | 24 | OBJBUS | PostLoad | `_nv004082rm` | `_nv018655rm` | yes: gpu/bus_stage.rs | gpu-bus-stage-validation.json | - | kernel providers and engine state |
| 142 | PostLoad | 25 | KernelBus | PostLoad | `_nv003766rm` | `_nv039597rm` | no | - | - | body |
| 143 | PostLoad | 28 | Pmu | PostLoad | `_nv004587rm` | `_nv051861rm` | no | - | - | body |
| 144 | PostLoad | 30 | OBJFBFLCN | PostLoad | `_nv004178rm` | `_nv027312rm` | no | - | - | body |
| 145 | PostLoad | 31 | Lpwr | PostLoad | `_nv003922rm` | `_nv043152rm` | no | - | - | body |
| 146 | PostLoad | 32 | GCX | PostLoad | `_nv003577rm` | `_nv029251rm` | no | - | - | body |
| 147 | PostLoad | 33 | Perf | PostLoad | `_nv004538rm` | `_nv050988rm` | no | - | - | body |
| 148 | PostLoad | 35 | VirtMemAllocator | PostLoad | `_nv004806rm` | `_nv026119rm` | no | - | - | body |
| 149 | PostLoad | 36 | GraphicsManager | PostLoad | `_nv003638rm` | `_nv034083rm` | no | - | - | body |
| 150 | PostLoad | 41 | KernelGraphics | PostLoad | `_nv003847rm` | `_nv041068rm` | part: gpu/gr_fecs_start.rs (`_nv033633rm` only) | gpu-pmu-level9-validation.json | 9 (not run) | the rest of the body; kernel providers |
| 151 | PostLoad | 42 | OBJINFOROM | PostLoad | `_nv004288rm` | `_nv037348rm` | no | - | - | body |
| 152 | PostLoad | 45 | OBJDISP | PostLoad | `_nv004131rm` | `_nv004131rm` | - | - | - | removed by the sweep on a V100 (display fuse); never dispatched |
| 153 | PostLoad | 70 | OBJSEC2 | PostLoad | `_nv004438rm` | `_nv055934rm` | no | - | - | body |
| 154 | PostLoad | 71 | KernelFifo | PostLoad | `_nv003820rm` | `_nv040427rm` | no | - | - | body |
| 155 | PostLoad | 72 | OBJFIFO | PostLoad | `_nv004198rm` | `_nv028310rm` | no | - | - | body |


### 2.1 Counts (callback instances; the nine instances of OBJCE and KernelCE and the three of OBJMSENC each count)

| Pass | rows | dispatched on a V100 | verified body | part | constant leaf, no entry yet | no body | never dispatched (engine removed) |
|---|---|---|---|---|---|---|---|
| PreInit (Unlocked + Locked) | 24 | 30 | 3 | 2 | 0 | 25 | 2 |
| Init (Unlocked + Locked) | 59 | 76 | 8 | 4 | 0 | 64 | 3 |
| PreLoad | 5 | 13 | 0 | 0 | 0 | 13 | 0 |
| Load | 43 | 50 | 10 | 1 | 2 | 37 | 3 |
| PostLoad | 24 | 23 | 1 | 1 | 0 | 21 | 1 |
| **Total** | **155** | **192** | **22** | **8** | **2** | **160** | **9** |

192 = the oracle's 189 plus KernelNvlink's three (see the construction caveat). "verified body"
counts a body whose GV100 path has an instruction oracle, whether or not a kernel provider
exists; of the 22, fifteen are plugged into the dispatcher in step 1 (`gpu/engine_bodies.rs`),
OBJTMR Load is verified but needs the timer lists of a constructed OBJTMR, and six (Graphics Load,
OBJACR InitLocked and Load, Pmu Load, OBJSEC2 Load, OBJFIFO Load) are run only by the direct path
with level-specific providers. Levels 8 and 9 have never run on hardware.

Presence callbacks (PreInit sweep, before any stage callback): non-default IsPresent of OBJVBIOS
`_nv060121rm`, Hshub `_nv035775rm`, Nvlink `_nv047433rm`, KernelNvlink `_nv042034rm` (HAL +0x100),
KernelGraphics `_nv041039rm`, KernelCE `_nv039788rm` (nine) and OBJDISP `_nv023911rm`; every other
engine goes through the default to GPU+128 `_nv030195rm`. None has a Rust body. All answer 1 in the
emulation except GPU+128 for KernelDisplay [E].

## 3. Order of migration

### 3.1 The rule that decides the order

A stage pass stops at the first callback without a body, and the first callback of PreInit is
OBJVBIOS PreInitLocked `_nv060193rm`. Reaching any later body through the passes therefore needs
one of two things for every engine in front of it: all of its callbacks up to that point, or the
engine not being constructed. The second is the only form of omission this plan uses, because it
is the original's own semantics for a null object and it is recorded (`Absence::Omitted`,
`omitted()`); a callback of a constructed engine is never skipped and never answered for. The
`bringup` parameter then has one meaning, **how far first open may proceed**, as a position in
the original sequence, and each value names the engine subset it constructs.

Consequence: an engine can be constructed only when all its callbacks up to the limit exist.
The table lists, per engine a direct level uses, what exists and what blocks constructing it.
Constructors and unloads that exist and are verified sit outside table 2; they are named under
the table.

| Level | Engine | Verified callbacks | Callbacks without a complete body |
|---|---|---|---|
| 1 | OBJMC | PreInitUnlocked `_nv043631rm`; InitUnlocked `_nv043629rm`; InitLocked `_nv043628rm`; Load `_nv043630rm` | ConstructEngine `_nv043560rm`; StateDestroy `_nv043626rm` |
| 2 | OBJTMR | InitLocked `_nv059663rm`; Load `_nv059665rm` | ConstructEngine `_nv059547rm`; PreInitLocked `_nv059666rm`; InitUnlocked `_nv059664rm`; Unload `_nv059667rm`; StateDestroy `_nv059662rm` |
| 4 | OBJBUS | PreInitLocked `_nv018656rm`; InitLocked `_nv018653rm`; Load `_nv018654rm`; PostLoad `_nv018655rm` | ConstructEngine `_nv018445rm`; PreUnload `_nv018657rm`; Unload `_nv018658rm` |
| 4 | KernelBus | - | ConstructEngine `_nv039327rm`; PreInitLocked `_nv039599rm`; InitLocked `_nv039595rm` (part); PreLoad `_nv039600rm`; Load `_nv039596rm`; PostLoad `_nv039597rm`; PreUnload `_nv039601rm`; Unload `_nv039602rm`; PostUnload `_nv039598rm`; StateDestroy `_nv039591rm` |
| 5 | MemorySystem | - | ConstructEngine `_nv044436rm`; PreInitUnlocked `_nv045897rm`; PreInitLocked `_nv045895rm`; InitUnlocked `_nv045883rm`; InitLocked `_nv045882rm`; Load `_nv045893rm` (part); PostLoad `_nv045894rm`; PreUnload `_nv045898rm`; Unload `_nv045899rm`; StateDestroy `_nv045879rm` |
| 6 | OBJFIFO | Load `_nv028309rm` | ConstructEngine `_nv027761rm`; InitLocked `_nv028307rm`; PostLoad `_nv028310rm`; Unload `_nv028312rm`; StateDestroy `_nv028305rm` |
| 7 | Graphics | Load `_nv033665rm` | ConstructEngine `_nv031719rm`; PreInitLocked `_nv033667rm` (part); InitLocked `_nv033663rm` (part); PreUnload `_nv033668rm`; Unload `_nv033671rm`; PostUnload `_nv033666rm`; StateDestroy `_nv033661rm` |
| 8 | OBJLSFM | - | ConstructEngine `_nv043185rm`; PreInitLocked `_nv043239rm` (part); InitLocked `_nv043236rm` (part); Load `_nv043238rm`; StateDestroy `_nv043234rm` |
| 8 | OBJACR | InitLocked `_nv016955rm`; Load `_nv016956rm` | ConstructEngine `_nv016731rm`; PreInitLocked `_nv016961rm`; Unload `_nv016962rm`; StateDestroy `_nv016954rm` |
| 9 | Pmu | Load `_nv051860rm` | ConstructEngine `_nv051982rm`; PreInitLocked `_nv052516rm`; InitLocked `_nv051858rm` (part); PostLoad `_nv051861rm`; Unload `_nv052517rm`; PostUnload `_nv052515rm`; StateDestroy `_nv004598rm` |
| 9 | OBJSEC2 | Load `_nv055933rm` | ConstructEngine `_nv055607rm`; InitUnlocked `_nv055926rm`; PostLoad `_nv055934rm`; Unload `_nv055940rm`; StateDestroy `_nv055924rm` |
| 9 | KernelGraphics | - | ConstructEngine `_nv041005rm`; InitLocked `_nv041066rm`; Load `_nv041067rm`; PostLoad `_nv041068rm` (part); PreUnload `_nv041069rm`; Unload `_nv041070rm`; StateDestroy `_nv041065rm`; IsPresent `_nv041039rm` |

Verified outside table 2: constructors `mc_init::construct_engine` (`_nv043560rm`),
`intr_init::construct_engine` (`_nv037522rm`), `bus_stage::construct_engine` (`_nv018445rm`); unloads
OBJFIFO `_nv028312rm` (`fifo/load.rs`), Graphics `_nv033671rm` (`gr_unload.rs`) and PostUnload
`_nv033666rm` (`gr_fecs_start.rs`), OBJACR `_nv016962rm` (`acr_unload.rs`), Pmu `_nv052517rm`
(`pmu_unload.rs`), OBJSEC2 `_nv055940rm` (`falcon_ls_start.rs`). The table above counts them as
missing because the script only knows table 2's slots; they are not missing.

### 3.2 Steps

Each step ends with: `tools/validate_all.sh` passes; for a step that changes what a level does on
hardware, one run of that level on `0000:b3:00.0` under the standing approval, with the notes of
the last direct run of the same level as the expectation. Levels 8 and 9 keep needing the user's
explicit yes (`CLAUDE.md`).

| Step | Content | Hardware effect | Done when |
|---|---|---|---|
| 1 (done) | Core engine set, dispatcher, tables, fifteen bodies, order oracle | none | `reports/first-open-integration-step1-validation.json` |
| 2 | Kernel owner: one `EngineSet` and one `engine_bodies::States` per device in `device_software`; kernel `stage_path.rs` implementing `base_pre_init::Services`, `bringup::EngineBackend`, `base_load::Services`, `base_post_load::Services` over `Dispatcher`, with every non-engine service that has no producer returning unavailable and naming itself (the existing pattern of `pf_software.rs`). The engine subset is empty at `bringup=0`, so the default open still stops before any write, now at the first unavailable pre-stage step instead of at PF PreInit | none at `bringup=0` | guest tests show the same `EOPNOTSUPP` and the named step; `omitted()` logged |
| 3 | Pre-stage of `_nv000790rm` in production, in order (section 4): GPU+911/+912/+91f stores, display fuse read, VBIOS image, devinit policy, **engine reset, timer InitLocked, GPU+96f**, PCI subsystem read, POST gate. `bringup>=2` allows the path past the reset; levels 3 and 2 then run through production (the original's order is reset, then timer, which is what the direct path does at level 3) | levels 2 and 3 through production | level 3 notes equal: PMC enable 0x1fecdff1, 0x1140 = 0x8c0001fe, PTIMER written |
| 4 | Pass prologues with real producers, as far as a subset needs them: PF PreInit (`pf.rs` services: `_nv030841rm`, `_nv030826rm`, `_nv031055rm`), base PreInit prologue (branding, internal client/device/subdevice from the RM API owner, chip info control, register access map, Falcon and video engine lists), GPU+128 `_nv030195rm`, Init pre-hook GPU+c8 and tail (GPU+630, GPU+8c8), Load prologue (SR-IOV init and default client share are constant leaves on GV100 per `gv100-hal-stub-bodies.json`) | none new | the three passes complete over the subset {} on hardware with zero engine callbacks and no register write beyond step 3 |
| 5 | Subset {OBJMC, KernelMc, Intr}: all their stage callbacks exist (table 2); add the Intr table builder provider (`intr_table.rs`), `kbifCheckAndRearmMSI` and `intrSetIntrEn` between Init and Load only if KernelBif is constructed (it is not: recorded). **Level 1 migrates**: OBJMC Load runs at Load position 7 through production. Teardown stays the level's PMC enable write-back until step 9 | level 1 through production | level 1 notes equal |
| 6 | OBJTMR: implement PreInitLocked `_nv059666rm` and InitUnlocked `_nv059664rm`, plug `timer::load::state_load`; OBJBUS joins (complete). **Level 2 completes** (InitLocked runs a second time in Init, as in the original: transcript 48182-48184) | PTIMER written twice | notes equal; second write observed |
| 7 | KernelBus: PreInitLocked `_nv039599rm`, the rest of InitLocked `_nv039595rm` around the BAR2 part, PreLoad `_nv039600rm`, Load `_nv039596rm`, PostLoad `_nv039597rm` (BAR1 bind); placement producers from MemoryManager/KernelMemorySystem either as constructed engines or, as today, computed by `mmu/placement.rs` with those engines omitted and recorded. **Level 4 migrates** | level 4 through production | 0x1714 = 0xc07fffa1, self-map read |
| 8 | MemorySystem: PreInitUnlocked, PreInitLocked (HAL +0x10d0 `_nv045895rm`), InitUnlocked, InitLocked, the rest of Load around the NVDEC step, PostLoad. **Level 5 migrates** | level 5 through production | NVDEC status 0, CPUCTL 0x10 |
| 9 | Unload and destroy passes (`_nv031223rm`, `_nv031222rm`, `_nv031210rm`/`_nv031209rm`) with their own oracle (the dispatch harness extends to them: the unload and destroy lists are already checked), and the shutdown wrapper `_nv000842rm` (section 4.2). The per-level restores of the direct path are replaced by the unload pass over the subset | restores through the passes | every level leaves the registers its direct run left |
| 10 | Graphics (+ GraphicsManager for the geometry record): rest of PreInitLocked `_nv033667rm` (this adds the clock-gating writes of transcript 37610-37712, which no level makes today: a new hardware step, to be announced as such), rest of InitLocked, PreUnload; **level 7 migrates**. OBJFIFO and KernelFifo: InitLocked `_nv028307rm`, `_nv040424rm`, PostLoad; **level 6 migrates**. In the original order Graphics Load (position 40) precedes OBJFIFO Load (72), the reverse of the direct path, and the host programming Graphics sees was done earlier by OBJACR Load; with OBJACR omitted the engine status words of the idle waits will read as at reset, which must be predicted before the run | levels 6 and 7 through production | level 7 notes equal except the declared order difference |
| 11 | OBJLSFM, OBJACR (PreInitLocked `_nv016961rm` is the missing piece), then Pmu, OBJSEC2, KernelGraphics: **levels 8 and 9 migrate**, each only after it has run once on hardware as a direct level or with the user's yes for the production form | levels 8 and 9 | as approved |
| 12 | **Delete `direct_bringup`**, `upper_levels`, `bar2_bringup` and the level-specific orchestration in `kernel/*_bringup.rs` (their provider implementations stay, now behind `engine_bodies`). Point of deletion: after step 10 for levels 1 to 7 if levels 8 and 9 are still unapproved (their code then moves behind the stage path unrun, as it is today), otherwise after step 11 | none | `bringup` only bounds progress; `tools/run_hardware_first_open.py` expectations keyed by position |

Steps 5 to 8 can be reordered among themselves only as far as the lists allow: an engine earlier
in `List::Init` blocks a later one only if it is constructed.

## 4. Around the stages

### 4.1 Before `_nv031503rm` (spine dossier 3.2; numbers are its step numbers)

| # | Step | Needed for the stages because | Rust today |
|---|---|---|---|
| 1 | BAR0 mapping | everything | exists (`kernel/gpu.rs`, `register_aperture.rs`) |
| 2 | DMA / IO VA space | allocations of ACR, PMU | `kernel/dma.rs`; vaspace creation missing |
| 4, 5a-5c | GPU manager instance, GPUs lock, device, `gpumgrAttachGpu`: OBJGPU with four binders, property bytes, **child construction** | this is where the engine set and each engine's constructor run; step 2 of this plan puts `EngineSet::gv100` here | CPU factory builds the GPU image only; probed-GPU table and all-GPU lock owner missing (`HANDOFF.md`) |
| 5d | GPU+911 = GPU+912 = 1, registry `RMProcessNonStallIntrInLocklessIsr`, GPU+91f, `PreserveVideoMemoryAllocations`, GPU+979 | Graphics Load reads GPU+911; today a constant (`FIRST_OPEN_GPU_911`) | not stored |
| 6 | `clInitPcie` `_nv019457rm` | writes 0x88080, 0x88114 (transcript 198-202 [I]) | missing |
| 9 | display fuse 0x21c04 bit 0 → console parameters skipped | decides the display engines' removal | read only by the level-7 inventory |
| 14 | `_nv060180rm` → GPU+929 | closes the POST gate | missing |
| 15 A.1 | `_nv059933rm` VBIOS image into OBJVBIOS | OBJVBIOS PreInitLocked, Graphics override table, PF PreInit (OBJVBIOS+58c) | PROM capture and parsers exist (`gpu/rom*.rs`, `kernel/rom_acquire.rs`); the routine and its PMU wait (transcript 24754-37278, dossier Q3) are not reproduced |
| 15 A.3 | `_nv060116rm` devinit policy | sets OBJVBIOS policy bytes | missing |
| 15 A.4 | **engine reset** `(OBJMC+130)` = `_nv043609rm`, list `_nv017895rm(&l, 0xb3)`, delay 0 | every later register sequence assumes it | `gpu/mc_reset.rs` [E], level 3 ran |
| 15 A.5 | **timer init**: OBJTMR slot 0x168 = `_nv059663rm` | PTIMER for every timeout | `gpu/timer/init.rs` [E], level 2 ran |
| 15 A.6 | **GPU+96f = 1** | read by later bodies | not stored |
| 15 A.7 | `_nv059940rm` | lid behaviour, OBJVBIOS slot +0x100 | missing |
| 17 | PCI subsystem id read 0x8802c | vendor registry | missing |
| 19 | POST gate: GPU+0x608 `_nv031121rm`(2) = bit 1 of 0x2240c; set → no POST | must refuse, not guess, when the bit is clear | missing |
| 21, 23, 25 | the three stage wrappers | | `gpu/stage.rs` [E] |
| 24 | `_nv039091rm` kbifCheckAndRearmMSI, `_nv037755rm(pIntr, 0)` | between Init and Load | missing |

Step 3 of this plan implements 5d, 9, 15 A.4 to A.6, 17 and 19 exactly and represents 6, 14,
15 A.1, A.3 and A.7 as unavailable steps. For a bring-up run those five are the pre-stage
counterpart of an omitted engine: a fixed, logged list of steps not taken, which keeps the run
from being reported as the original's sequence. Each needs a body before `omitted()` can be zero.

### 4.2 Shutdown `_nv000842rm` (dossier 3.6)

| Order | Original | Plan |
|---|---|---|
| 1 | free the internal RM API objects (`_nv000847rm`) | with step 4 (internal client) |
| 2 | GPUs lock for module DESTROY, power management and NBSI teardown, `clTeardownPcie` | with their init counterparts |
| 3 | **`_nv031223rm` gpuStateUnload** when `nvp` flag 0x8: interrupt disable list (`_nv017895rm`, `_nv037737rm`), Unload over the unload list (table +0x80), PostUnload (+0x88), PreUnload (+0x78) from `_nv031222rm`, GPU slots +0x360, +0x300 | step 9: implement over `EngineSet::list(List::Unload)` with an oracle from the same harness; the exact PreUnload site is open (dossier Q10) |
| 4 | **`_nv031210rm` gpuStateDestroy** when flag 0x4 (`_nv031209rm`, `_nv000076rm`): StateDestroy over the destroy list | step 9; this is the path that crashed in the 2026-11-19 incident (`_nv028312rm` → … → `_nv028263rm`), so its FIFO branch deserves an assembly-level read first |
| 5 | detach (`_nv031382rm`), destroy device, free the GPUs lock, unmap BAR0 | step 9 |

A first open that fails goes to the same routine (dossier 3.2, "Failure paths"), so the unload and
destroy passes must tolerate a set that stopped anywhere: they run over what the flags at
`nvp+0x48` say was reached. The engine set already keeps removed engines out of all four lists.

## 5. What step 1 does not establish

| Not established | Settled by |
|---|---|
| The engine list of a physical V100 at the same point (KernelNvlink present there, absent in the emulation) | reading `_nv041910rm`'s failure path in the emulation log, or a kprobe on `_nv031220rm` under the original reading GPU+da0 (needs the user's agreement) |
| `_nv026850rm` / `_nv026844rm` when re-acquiring the GPUs lock fails | read at instruction level for `_nv026850rm` only; no oracle case, because the lock is original code in the harness and never fails there |
| The class-database half of `_nv030262rm` and the second loop of the sweep (classes without an engine) | owner of `rmapi/providers/class_db.rs`; the harness can record `_nv030260rm` calls |
| The PF wrappers around the base passes on a constructed GPU (`_nv031221rm`, `_nv031218rm`) and the unload/destroy passes | extend the harness: call the wrappers instead of the base passes; add `_nv031223rm`, `_nv031210rm` |
| That any body runs correctly behind the dispatcher on hardware | steps 5 onwards, one level at a time |

## 6. Update of 2026-11-20: construction-time state, 23 connected callbacks, coverage and ranking (core and emulation only)

Record of `reports/first-open-integration-step2-validation.json`. Evidence labels as above.
This work did **not** do step 2 or step 3 of section 3.2 as written there (kernel owner,
pre-stage in production): both are kernel work. It did their core side: what the engine
states hold at construction, more bodies behind the dispatcher, and an oracle that runs
original callbacks inside the original passes. `tools/validate_all.sh` was not run.

### 6.1 What changed

| Piece | State |
|---|---|
| Construction-time state | **new**: `gpu/engine_construct.rs`. `gv100()` returns the States of OBJMC, KernelMc, Intr, OBJTMR, OBJBUS as the creation leaves them (zeroed object, GV100 property-binder values, the verified constructors `_nv037522rm` and `_nv018445rm`), the GPU bytes the bodies take (`GV100_GPU`, GPU+4dd8 = 1 from `_nv005825rm`), Intr+3f7 = 1, OBJTMR+24e = 0, empty timer lists, and `child_present()` for the GPU child pointers. Every field equals the object the original constructs [E: `construct` lines of the live oracle]. Fields of engines without a Rust constructor (Perf+337, MemorySystem+4384, KernelGmmu+4a0) are caller-supplied |
| More callbacks | **new**: `gpu/engine_bodies_more.rs`, `MoreEngines` = `FirstEngines` + OBJTMR PreInitLocked `_nv059666rm`, InitUnlocked `_nv059664rm`, Load `_nv059665rm`, and the constant leaves OBJHSHUBMANAGER InitLocked `_nv035792rm`, VirtMemAllocator PostLoad `_nv026119rm`, OBJSEC2 PostLoad `_nv055934rm`, KernelFifo Load `_nv040425rm`, OBJDPAUX Load `_nv026431rm` [A: REA listings, evidence ids in the module header] |
| Live oracle | **new**: `tools/check_gpu_engine_live_binary.py` → `target/gpu-stage/original-engine-live.txt`. The 23 connected callbacks run as original instructions in their place inside `_nv031220rm`, `_nv031215rm`, `_nv031217rm` over the constructed GPU; register reads come from the physical transcript (per-callback windows); every callee, register access, changed byte and status is recorded [E] |
| Rust comparison | `gpu::engine_bodies_more::tests::the_connected_bodies_do_what_the_original_does_inside_the_passes`: the Rust passes over `Dispatcher<MoreEngines>`, starting from `engine_construct::gv100`, replay all 23: same accesses, callees, state bytes, status, lock state; same walk of 189 callbacks |
| Survey | **new**: `tools/check_gpu_engine_live_binary.py SURVEY` → `reports/gv100-engine-callback-survey.json`: each target with earlier same-class callbacks as context (current generated report: 105 complete on the constructed state; 3 worker timeouts, with context unknown). Planning evidence |
| Coverage and ranking | **new**: `tools/first_open_coverage.py` → `reports/first-open-coverage.json` |

Corrections to earlier sections. Section 2 rows 6 and 37 (OBJTMR PreInitLocked, InitUnlocked),
40 (OBJHSHUBMANAGER InitLocked), 148 (VirtMemAllocator PostLoad) and 153 (OBJSEC2 PostLoad)
said "no body"; rows 128 and 130 said "needs an entry": all seven are connected now, and row
97 (OBJTMR Load) is connected for the constructed (empty) lists. Section 2.1's counts are
replaced by 6.2. Section 3.2 step 6 ("implement PreInitLocked `_nv059666rm` and InitUnlocked
`_nv059664rm`, plug `timer::load::state_load`") is done in core; what remains of OBJTMR is
its constructor `_nv059547rm`, the event-creation callee `_nv006684rm` as a kernel service,
the owner of queued events for Load, Unload and StateDestroy.

### 6.2 Coverage (callback instances, as in 2.1)

| Pass | rows | dispatched | connected | verified, blocked | part | no body |
|---|---|---|---|---|---|---|
| PreInit | 22 | 30 | 4 | 0 | 2 | 24 |
| Init | 56 | 76 | 9 | 1 | 4 | 62 |
| PreLoad | 5 | 13 | 0 | 0 | 0 | 13 |
| Load | 40 | 50 | 7 | 5 | 1 | 37 |
| PostLoad | 23 | 23 | 3 | 0 | 1 | 19 |
| **Total** | **146** | **192** | **23** | **6** | **8** | **155** |

"verified, blocked": a verified Rust body exists but its inputs are state that constructors or
callbacks without a complete body produce. In the context-assisted survey on the constructed
state [E: survey], OBJFIFO Load and Pmu Load return 0x1f, Graphics Load stops in a MemorySystem
callee, and OBJACR InitLocked returns 0. The MemorySystem Load, MemorySystem PostLoad and
OBJACR Load workers time out at 240 s without returning a worker record. Their callback
progress and earlier-callback context are unknown; these incomplete rows do not show that
the callbacks reached or waited at a particular operation.

| callback | body | Rust | blocked by | inputs |
|---|---|---|---|---|
| OBJACR InitLocked | `_nv016955rm` | gpu/acr_load.rs | OBJACR ConstructEngine; OBJACR PreInitLocked; OBJLSFM ConstructEngine; OBJLSFM PreInitLocked; OBJLSFM InitLocked; MemoryManager InitLocked | the region requests OBJLSFM InitLocked registers, the constructor's properties (OBJACR+37f, +385, +388), the placement of the region descriptors in framebuffer memory |
| OBJACR Load | `_nv016956rm` | gpu/acr_load.rs, acr_load_bar2.rs | OBJACR InitLocked; OBJLSFM InitLocked; KernelBus InitLocked; OBJSEC2 ConstructEngine; OBJSEC2 InitUnlocked; Pmu ConstructEngine | the region records of InitLocked, the composed region image, BAR2, the SEC2 Falcon object, the PMU function at +2f8 |
| Pmu Load | `_nv051860rm` | gpu/pmu_ls_start.rs, pmu_fbq.rs, pmu_irq_service.rs | Pmu ConstructEngine; Pmu InitLocked; OBJACR Load; KernelBus InitLocked | instance block and surface of Pmu InitLocked, the authenticated image descriptor (boot vector, OS word), BAR2, the Lpwr and GCX children |
| Graphics Load | `_nv033665rm` | gpu/gr_load_sequence.rs, gr_load.rs, gr_zbc.rs, memsys_zbc.rs | Graphics ConstructEngine; Graphics PreInitLocked; Graphics InitLocked; GraphicsManager InitLocked; KernelGraphics InitLocked | Graphics+15a2/+50/+188c and the GRinfo record (InitLocked and GraphicsManager), the netlist lists, GPU+911 (pre-stage step 5d); the survey run also stops in a MemorySystem callee (_nv045272rm), whose producer is not established |
| OBJSEC2 Load | `_nv055933rm` | gpu/falcon_ls_start.rs | OBJSEC2 ConstructEngine; OBJSEC2 InitUnlocked; OBJLSFM InitLocked; OBJACR Load; Pmu Load | the light-secure registration, the image the HS ACR authenticated, the PMU command transport |
| OBJFIFO Load | `_nv028309rm` | fifo/load.rs | OBJFIFO ConstructEngine; OBJFIFO InitLocked; KernelFifo ConstructEngine; KernelFifo InitLocked | the KernelFifo engine table and PBDMA count, the channel-id managers and runlist owner buffers of OBJFIFO InitLocked, the context-switch timeout of the constructor, the GPU override table GPU+6a38 (pre-stage) |

### 6.3 What the live oracle shows against the physical transcript [E vs T]

The callback ranges below are the live harness windows; map segment boundaries do not widen them.
Segment 12 (37591-37596) lies wholly inside OBJBUS PreInitLocked's observed window and the
harness comment records that the KernelGmmu fault-buffer reads are reached through the
OBJBUS-to-KernelBus callee path. Segment 13 (37597-37609) crosses the end of that window;
its 37604-37609 tail is separately map-attributed to KernelBus and is not OBJBUS execution
window evidence. Segment 34 (107705-107727) crosses the start of OBJBUS InitLocked's
107714-107727 window; lines 107705-107713 are separately map-attributed to KernelGmmu and
are not OBJBUS execution-window evidence. The same segment membership alone does not prove
a callback executed those lines.

| Callback | Lines | Result |
|---|---|---|
| OBJMC Load | 139243-139246 | equal |
| KernelMc Load | 139247-139248 | equal |
| OBJBUS InitLocked | 107714-107727 | equal: the seven fuse words are read by GPU+598 `_nv030482rm`, called once because GPU+4dd8 = 1 (the segment map attributes the lines to KernelGmmu) |
| OBJTMR InitLocked | 48182-48184 | same accesses; the time written is the fixture's clock |
| OBJBUS Load | 140573-140587 | same accesses; first 0x1140 write is 0x8c0001f0 in emulation and 0x8c0001fe physically. The pre-stage engine reset (4.1 step 15 A.4) runs `_nv018640rm`, which ORs 0xe into OBJBUS+668; a production path must run the pre-stage before this Load to equal the trace |
| OBJBUS PreInitLocked | 37591-37603 | one more read in emulation (0x100a0c inside KernelBus+168 `_nv039317rm`) |
| OBJMC InitLocked | 48161-48181 | one more read physically (0x13718c) in front; lines 48162-48181 are the I2C port reset reached through slot 1b0 of the I2c object, `_nv036695rm` (the segment map attributes them to Pmgr) |
| OBJTMR Load | 139250-139259 | no access in emulation, ten physically: an alarm is queued by then on a physical first open. Which earlier callback schedules it is not established; `timer_state_load` refuses a non-empty list |

### 6.4 Missing bodies of the compute path, ranked

Method and limits are in the header of `tools/first_open_coverage.py`: a missing body blocks a
verified callback of its own engine (3.1) and every verified callback that names it among the
producers of its inputs, transitively. "later in walk" is the other reading (a pass stops at
the first callback without a body): verified callback instances of compute-path engines
dispatched after it. Sizes are the body symbol's and the static call tree's
(`reports/gv100-engine-call-trees.json`, decompiler-derived [D]); register counts are that
tree's and the survey run's [E]; transcript lines are the segment map's attribution with its
confidence only as segment-map candidates; observed callback windows govern trace comparison.
The complete current ranking and full register lists are generated by
`python3 tools/first_open_coverage.py --markdown` and recorded in
`reports/first-open-coverage.json` (`ranking`). The survey summary above lists every timed-out
job, including those absent from this ranking.

| rank | missing body | symbol | bytes (body / tree) | blocks | later in walk | registers (static tree; survey run: reads / writes / callees) | segment-map candidate lines | survey [E] |
|---|---|---|---|---|---|---|---|---|
| 1 | OBJLSFM ConstructEngine | `_nv043185rm` | 393 / 1882 | 7 | - | r 0 / w 0; - | - | not a stage callback |
| 2 | Pmu ConstructEngine | `_nv051982rm` | 1661 / - | 6 | - | -; - | - | not a stage callback |
| 3 | KernelBus ConstructEngine | `_nv039327rm` | 1114 / 3860 | 5 | - | r 0 / w 0; - | - | not a stage callback |
| 4 | KernelMemorySystem ConstructEngine | `_nv041583rm` | 485 / 102040 | 5 | - | r 1 / w 4; - | - | not a stage callback |
| 5 | MemorySystem ConstructEngine | `_nv044436rm` | 477 / 3810 | 5 | - | r 1 / w 0; - | - | not a stage callback |
| 6 | OBJACR ConstructEngine | `_nv016731rm` | 2277 / 17151 | 5 | - | r 0 / w 0; - | - | not a stage callback |
| 7 | OBJSEC2 ConstructEngine | `_nv055607rm` | 2054 / 7669 | 5 | - | r 0 / w 0; - | - | not a stage callback |
| 8 | MemorySystem Load (part) | `_nv045893rm` | 1068 / 106090 | 5 | 26 | r 24 / w 14; - | 139260-140404 (inferred_register_meaning, matched_pseudocode) | incomplete (timeout; earlier-callback context not returned): no end within 240 s; worker record not returned |
| 9 | KernelFifo ConstructEngine | `_nv040243rm` | 457 / 910 | 4 | - | r 0 / w 0; - | - | not a stage callback |
| 10 | MemoryManager ConstructEngine | `_nv043850rm` | 426 / 1904 | 4 | - | r 0 / w 0; - | - | not a stage callback |
| 11 | OBJTMR ConstructEngine | `_nv059547rm` | 198 / 1383 | 4 | - | r 0 / w 0; - | - | not a stage callback |
| 12 | Graphics ConstructEngine | `_nv031719rm` | 2181 / 55606 | 3 | - | r 0 / w 0; - | - | not a stage callback |
| 13 | KernelGmmu ConstructEngine | `_nv040666rm` | 1304 / 4756 | 3 | - | r 0 / w 0; - | - | not a stage callback |
| 14 | OBJFIFO ConstructEngine | `_nv027761rm` | 905 / 5324 | 3 | - | r 0 / w 0; - | - | not a stage callback |
| 15 | OBJGMMU ConstructEngine | `_nv029403rm` | 162 / 458 | 3 | - | r 0 / w 0; - | - | not a stage callback |
| 16 | GraphicsManager ConstructEngine | `_nv033946rm` | 579 / 722 | 2 | - | r 0 / w 0; - | - | not a stage callback |
| 17 | KernelGraphics ConstructEngine | `_nv041005rm` | 922 / 1718 | 2 | - | r 0 / w 0; - | - | not a stage callback |
| 18 | KernelGraphics PostLoad (part) | `_nv041068rm` | 231 / 93630 | 2 | 3 | r 1 / w 3; r 41 / w 0 / c 1 | 166380-167097 (matched_pseudocode) | stops after earlier same-class callbacks as context: Invalid memory read (UC_ERR_READ_UNMAPPED) at 0x10662dfb _nv032933rm |

In dispatch order the first missing callbacks of compute-path engines are MemorySystem
PreInitUnlocked `_nv045897rm` and PreInitLocked `_nv045895rm`, KernelMemorySystem PreInitLocked
`_nv041691rm`, MemoryManager PreInitLocked `_nv044123rm`, KernelBus PreInitLocked `_nv039599rm`,
Graphics PreInitLocked `_nv033667rm` (part), OBJLSFM PreInitLocked `_nv043239rm` (part), OBJACR
PreInitLocked `_nv016961rm`, Pmu PreInitLocked `_nv052516rm` (`first_missing_in_walk`).

Cheap candidates the survey points at (complete with status 0, no register access, no callee,
no state change on the constructed state; each still needs an instruction-level reading,
because such a run does not show a constant): Pmu PreInitLocked `_nv052516rm` (123 bytes), Pmu
PostLoad `_nv051861rm`, KernelPmu InitLocked `_nv042134rm`, OBJLSFM Load `_nv043238rm`, KernelBus
PreLoad `_nv039600rm`, KernelMemorySystem Load `_nv041689rm`, MemorySystem PostLoad
`_nv045894rm`, MemoryManager PostLoad `_nv044122rm`, OBJFBFLCN InitLocked `_nv027306rm`, GCX
PostLoad `_nv029251rm`, OBJVOLT Load `_nv060810rm`.

### 6.5 Not established by this update

| Not established | Settled by |
|---|---|
| That any callee of the connected bodies has a Rust producer (the comparison answers callees from the oracle) | an audit of the 46 distinct callee symbols in the live oracle (23 of them the per-class interrupt registration methods) against core and kernel providers; kernel owner (step 2) |
| The connected bodies on the state a physical first open gives them (pre-stage and earlier callbacks ran) | pre-stage in the emulated sequence (extend the live harness with `_nv000790rm` steps 15 A.4 to A.6), then steps 3 and 5 on hardware |
| OBJTMR PreInitLocked with OBJTMR+24e set; OBJTMR Load with queued events; who queues the alarm before Load | an oracle case with the byte set; the scheduling callers of `_nv016384rm` / `_nv059564rm` |
| The dependency lists of the six blocked bodies at instruction level | per body, when its producers are implemented |
