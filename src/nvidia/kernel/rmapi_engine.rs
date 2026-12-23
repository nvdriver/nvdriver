//! Hardware `rmapi::channel::Engine` provider for a live GV100 GPU.
//!
//! Connects the verified RM API channel state machine (`nv_rs_core::rmapi::channel`)
//! to real GV100 hardware registers (BAR0 FIFO/CCSR/runlist/preempt/timer/bus flush)
//! and VRAM (instance blocks, USERD clear, runlist buffers, context buffers via the
//! BAR0 PRAMIN window `0x1700` / `0x700000`, saving and restoring `0x1700`).
use crate::irq::{IrqCallbacks, NONE, WAKE_THREAD};
use crate::kernel_vec::KernelVec;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::bar0_poll::is_pri_fault_word;
use nv_rs_core::gpu::chip_arch::ArchFamily;
use nv_rs_core::gpu::gv100_irq_service::{
    StormGuardedServicer, PMC_BIT_PGRAPH, PMC_INTR_EN_SET_0, XVE_EOI,
};
use nv_rs_core::gpu::legacy_hal::{
    self,
    chip::{ChipId, ChipProfile as LegacyChipProfile},
    fifo as legacy_fifo, mmu_v1, mmu_v2_pascal, MmioOp,
};
use nv_rs_core::gpu::rc_recovery::{
    KernelMigManager, MigComputeInstance, MigGiProfile, MigGpuInstance,
};
use nv_rs_core::gpu::registers::RegisterIo;
use nv_rs_core::gpu::thermal_power::{
    ClockPerfTable, FanPolicyState, NvTemp, PowerPolicyState, ThermalPolicyState,
    ThermalThrottleLevel, NV_THERM_TEMP1_SENSOR_TSENSE_BASE,
};
use nv_rs_core::mmu::ramin::Aperture;
use nv_rs_core::rmapi::channel::{
    ContextBuffer, Engine, GrObject, Instance, KernelIds, Phase, PromoteEntry, RamfcPolicy,
    RunlistOwner, CONTEXT_BUFFERS, RUNQUEUES,
};
use nv_rs_core::rmapi::status;
use nv_rs_core::uvm::replayable_faults::{
    CoalescedFault, FaultPageMapper, ReplayType, ReplayableFaultRing, ServiceSummary,
};

unsafe extern "C" {
    fn nv_rs_pci_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_read32_irq(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32_irq(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_bar1_map(pci: *mut c_void, offset: u64, bytes: u64) -> i32;
    fn nv_rs_pci_bar1_unmap(pci: *mut c_void);
    fn nv_rs_pci_bar1_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_bar1_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_rmapi_userd_block_available(gpu_id: u32, block: u32, owner: u64) -> bool;
    fn nv_rs_pci_bar1_bytes(pci: *mut c_void, bytes: *mut u64) -> i32;
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_test_pb_variant() -> u32;
    fn nv_rs_test_sysmem_block(gpu_id: u32, bytes: u64, dma_out: *mut u64, cpu_out: *mut *mut c_void) -> i32;
    fn nv_rs_test_skip() -> u32;
    fn nv_rs_test_compute_first() -> u32;
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_pascal_tlb_ack() -> u32;
    fn nv_rs_os_schedule_tick();
    fn nv_rs_live_pci_irq() -> bool;
    fn nv_rs_irq_bind(irq: *mut c_void, ops: *const IrqCallbacks, context: *mut c_void) -> i32;
    fn nv_rs_irq_arm(irq: *mut c_void) -> i32;
    fn nv_rs_irq_quiesce(irq: *mut c_void) -> i32;
    fn nv_rs_uvm_alloc_fault_ring(
        gpu_id: u32,
        dma_out: *mut u64,
        cpu_out: *mut *mut c_void,
        dev_out: *mut *mut c_void,
        entries_out: *mut u32,
    ) -> i32;
    fn nv_rs_uvm_free_fault_ring(dev_ptr: *mut c_void, cpu_ptr: *mut c_void, dma_addr: u64);
    fn nv_rs_uvm_fault_poll_start();
    fn nv_rs_uvm_fault_poll_stop();
    fn nv_rs_runtime_request_gr_reset(pci: *mut c_void) -> i32;
    fn nv_rs_runtime_request_hshub_update(
        pci: *mut c_void,
        cfg0: u32,
        cfg1: u32,
        cfg2: u32,
        cfg6: u32,
    ) -> i32;
    fn nv_rs_rmapi_os_page_dma(gpu_id: u32, token: u64, page_index: u64, dma_out: *mut u64) -> u32;
    fn nv_rs_nvlink_link_log(
        gpu_a: u32,
        link_a: u32,
        gpu_b: u32,
        link_b: u32,
        state_a: u32,
        state_b: u32,
    );
    fn nv_rs_nvlink_hshub_log(
        gpu_id: u32,
        peer_id: u32,
        link_mask: u32,
        cfg0: u32,
        cfg1: u32,
        cfg2: u32,
    );
}

static GOLDEN_SCRATCH_INST: AtomicU64 = AtomicU64::new(0);

/// Bring-up probe: PDE slot address (main ctx VA) watched in pramin_write32/pramin_zero.
static PDE960_WATCH: AtomicU64 = AtomicU64::new(0);

/// Bring-up probe: main-ctx VA/phys/size recorded at promote (poll re-map probe).
static MAIN_VA_WATCH: AtomicU64 = AtomicU64::new(0);
static CTX_PHYS_WATCH: AtomicU64 = AtomicU64::new(0);
static CTX_SIZE_WATCH: AtomicU64 = AtomicU64::new(0);

/// Bring-up probe: arm the PDE960 watchpoint (called from tree PDE writes too).
pub(crate) fn watch_pde960(addr: u64) {
    PDE960_WATCH.store(addr, Ordering::Relaxed);
}

/// PRAMIN window serialization: the save/set/access/restore sequence on
/// PRAMIN_WIN_REG is not atomic, and trap-thread polls race ioctl-thread
/// writes (misdirected writes land in the wrong 64 KiB page — observed as
/// PDE960 zeroing 1s after promote with no host writer). Leaf spinlock:
/// acquired only around raw window sequences, never nested (write64 takes
/// it per 32-bit half via write32/read32). Threaded-IRQ contexts only.
static PRAMIN_WIN_LOCK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

struct PraminWinGuard;
impl PraminWinGuard {
    fn acquire() -> Self {
        while PRAMIN_WIN_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        PraminWinGuard
    }
}
impl Drop for PraminWinGuard {
    fn drop(&mut self) {
        PRAMIN_WIN_LOCK.store(false, Ordering::Release);
    }
}

/// Returns the scratch instance block VRAM physical address and global CB layout
/// used to recreate golden GR state after an RC `NV_PMC_ENABLE` GR reset.
pub(crate) fn golden_reset_params() -> Option<(u64, nv_rs_core::gpu::gr_golden::GlobalCtxBuffers)> {
    let inst = GOLDEN_SCRATCH_INST.load(Ordering::Acquire);
    if inst == 0 {
        return None;
    }
    Some((
        inst,
        nv_rs_core::gpu::gr_golden::GlobalCtxBuffers {
            bundle_cb_va: GOLDEN_BUNDLE_CB_VA,
            bundle_cb_size: GOLDEN_BUNDLE_CB_REG_SIZE,
            pagepool_va: GOLDEN_PAGEPOOL_VA,
            attrib_cb_va: GOLDEN_ATTRIB_CB_VA,
            attrib_cb_size: GOLDEN_ATTRIB_CB_SIZE,
        },
    ))
}

static mut FAULT_BATCH_SCRATCH: [CoalescedFault; 32] = [CoalescedFault::empty(); 32];
static mut SCRUB_PB_SCRATCH: [u32; nv_rs_core::gpu::gv100_ce_scrub::MAX_PUSH_DWORDS] =
    [0; nv_rs_core::gpu::gv100_ce_scrub::MAX_PUSH_DWORDS];

/// Per-GPU `(pci, irq_handle, generation)` table so multi-GPU systems never overwrite or steal
/// another GPU's cold IRQ registration across probes, reactivations, or Xid recovery re-arms.
static COLD_IRQ_PCI: [AtomicPtr<c_void>; MAX_LIVE_GPUS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_LIVE_GPUS];
static COLD_IRQ_HANDLE: [AtomicPtr<c_void>; MAX_LIVE_GPUS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_LIVE_GPUS];
static COLD_IRQ_GEN: [AtomicU64; MAX_LIVE_GPUS] = [const { AtomicU64::new(0) }; MAX_LIVE_GPUS];
static NEXT_COLD_IRQ_GEN: AtomicU64 = AtomicU64::new(1);

pub(crate) fn set_cold_irq_handle(pci: *mut c_void, handle: *mut c_void) {
    if pci.is_null() {
        return;
    }
    let next_gen = if handle.is_null() {
        0
    } else {
        NEXT_COLD_IRQ_GEN.fetch_add(1, Ordering::AcqRel)
    };
    for i in 0..MAX_LIVE_GPUS {
        if COLD_IRQ_PCI[i].load(Ordering::Acquire) == pci {
            COLD_IRQ_GEN[i].store(next_gen, Ordering::Release);
            COLD_IRQ_HANDLE[i].store(handle, Ordering::Release);
            if handle.is_null() {
                COLD_IRQ_PCI[i].store(core::ptr::null_mut(), Ordering::Release);
            }
            return;
        }
    }
    if handle.is_null() {
        return;
    }
    for i in 0..MAX_LIVE_GPUS {
        if COLD_IRQ_PCI[i]
            .compare_exchange(
                core::ptr::null_mut(),
                pci,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            COLD_IRQ_GEN[i].store(next_gen, Ordering::Release);
            COLD_IRQ_HANDLE[i].store(handle, Ordering::Release);
            return;
        }
    }
}

fn lookup_cold_irq_handle(pci: *mut c_void) -> (*mut c_void, u64) {
    if pci.is_null() {
        return (core::ptr::null_mut(), 0);
    }
    for i in 0..MAX_LIVE_GPUS {
        if COLD_IRQ_PCI[i].load(Ordering::Acquire) == pci {
            let handle = COLD_IRQ_HANDLE[i].load(Ordering::Acquire);
            let r#gen = COLD_IRQ_GEN[i].load(Ordering::Acquire);
            return (handle, r#gen);
        }
    }
    (core::ptr::null_mut(), 0)
}

/// Lockless BAR0 register accessor safe in hard-IRQ context (`nv_rs_pci_read32_irq` /
/// `nv_rs_pci_write32_irq` never acquire the sleeping `p->access` mutex).
struct IrqTopIo(*mut c_void);

impl RegisterIo for IrqTopIo {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let mut val = 0u32;
        if !self.0.is_null() {
            unsafe {
                let _ = nv_rs_pci_read32_irq(self.0, u64::from(offset), &mut val);
            }
        }
        Ok(val)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if !self.0.is_null() {
            unsafe {
                let _ = nv_rs_pci_write32_irq(self.0, u64::from(offset), value);
            }
        }
        Ok(())
    }
}

unsafe extern "C" fn live_irq_mask(ctx: *mut c_void) -> i32 {
    unsafe {
        if ctx.is_null() {
            return -22;
        }
        let eng = &mut *ctx.cast::<LiveEngine>();
        eng.irq_armed = false;
        if !eng.pci.is_null() {
            let mut irq_io = IrqTopIo(eng.pci);
            let _ = StormGuardedServicer::mask_all(&mut irq_io);
        }
        0
    }
}

unsafe extern "C" fn live_irq_unmask(ctx: *mut c_void) -> i32 {
    unsafe {
        if ctx.is_null() {
            return -22;
        }
        let eng = &mut *ctx.cast::<LiveEngine>();
        if eng.pci.is_null()
            || eng.irq_servicer.active_mask == 0
            || eng.irq_servicer.stuck_mask != 0
        {
            return -5;
        }
        let mut irq_io = IrqTopIo(eng.pci);
        let _ = irq_io.write32(XVE_EOI, 0);
        let _ = irq_io.write32(PMC_INTR_EN_SET_0, eng.irq_servicer.active_mask);
        eng.irq_armed = true;
        0
    }
}

unsafe extern "C" fn live_irq_top(ctx: *mut c_void, _vector: u32) -> u32 {
    unsafe {
        if ctx.is_null() {
            return NONE;
        }
        let eng = &mut *ctx.cast::<LiveEngine>();
        if eng.irq_top_half() {
            WAKE_THREAD
        } else {
            NONE
        }
    }
}

unsafe extern "C" fn live_irq_thread(ctx: *mut c_void, _vector: u32) {
    unsafe {
        if ctx.is_null() {
            return;
        }
        let eng = &mut *ctx.cast::<LiveEngine>();
        eng.irq_thread_service();
    }
}

static LIVE_IRQ_OPS: IrqCallbacks = IrqCallbacks {
    mask: live_irq_mask,
    unmask: live_irq_unmask,
    top: live_irq_top,
    thread: live_irq_thread,
};

const NOTE_GOLDEN: u32 = 0x474f_0001;
const NOTE_GOLDEN_STEP: u32 = 0x474f_0002;
/// Golden step reported when the save succeeded but the runtime globals or patch
/// list could not be published (outside the golden_run_gm200 step range).
const NOTE_STEP_RUNTIME_SETUP: u32 = 0x100;
const NOTE_GOLDEN_MB0: u32 = 0x474f_0003;
const NOTE_GOLDEN_STAT: u32 = 0x474f_0004;
/// GM200 test channel notes start here (`run_test_channel_gm200`).
const NOTE_TEST_CHANNEL: u32 = 0x4348_0001;
const NOTE_IRQ_SERVICED: u32 = 0x4952_0001;
const NOTE_IRQ_STORM: u32 = 0x4952_0002;
const NOTE_SCRUB_CE: u32 = 0x5343_0001;
const NOTE_BAR1_EXTEND: u32 = 0x4231_0020;

const USERMODE_DOORBELL_REG: u64 = 0x81_0090;
/// GV100 internal CE scrubber channel: CE3 (`runlist 7`) has PCE 1 in 1:1 default mode
/// and PCE 1 + PCE 8 in NVLink mode (`GV100_NVLINK_PCE2LCE`). Reserved top TSG/ChID `0xffe`.
const SCRUB_RUNLIST: u32 = 7;
const SCRUB_TSG: u16 = 0xffe;
const SCRUB_CHID: u16 = 0xffe;
const SCRUB_GPFIFO_ENTRIES: u32 = 512;
const SCRUB_GPFIFO_VA: u64 = 0x1_0000_0000;
const SCRUB_PB_VA: u64 = 0x1_0000_1000;
const SCRUB_SEM_VA: u64 = 0x1_0000_2000;

const MMU_INVALIDATE_PDB_REG: u64 = 0x10_0cb8;
const MMU_INVALIDATE_REG: u64 = 0x10_0cbc;
const MMU_INVALIDATE_UPPER_REG: u64 = 0x10_0cec;
const GOLDEN_BUNDLE_CB_VA: u64 = 0x1_0000_6000;
/// The FE addresses the GLOBAL bundle CB up to at least 0x1e100 (the captured
/// activation writes; graphics.md:313 spans the bundle region to the pagepool VA),
/// far beyond the per-ctx 0x3000 the 0x408008 register reports. The activation's
/// writes beyond a 12 KiB mapping scribbled adjacent VRAM and the FE's later
/// compute-class fetches stalled — so allocate/map the full span everywhere.
const GOLDEN_BUNDLE_CB_SIZE: u32 = 0x2_0000;
/// The per-ctx size the SCC_RM_BUNDLE_CB_SIZE register reports (info34 << 8) —
/// register semantics stay stock; only our allocation/mapping grows.
const GOLDEN_BUNDLE_CB_REG_SIZE: u32 = 0x3000;
const GOLDEN_PAGEPOOL_VA: u64 = 0x1_0020_0000;
const GOLDEN_PAGEPOOL_SIZE: u64 = 0x2_0000;
const GOLDEN_CTX_VA: u64 = 0x1_0040_0000;
const GOLDEN_ATTRIB_CB_VA: u64 = 0x1_0100_0000;
const GOLDEN_ATTRIB_CB_SIZE: u32 = 0x98_2c00;
/// Maxwell runtime: the GR patch list page and the global buffers (bundle, page
/// pool, attribute) in every UVM space, at the top of UVM's internal range
/// `[0x1_0000_0000, 0x1_2000_0000)` (one 128 MiB directory slot).
const LEGACY_PATCH_VA: u64 = 0x1_1800_0000;
const LEGACY_GLOBALS_VA: u64 = 0x1_1801_0000;
const LEGACY_GLOBALS_END: u64 = 0x1_2000_0000;

const PRAMIN_WIN_REG: u64 = 0x1700;
const PRAMIN_BASE: u64 = 0x70_0000;
const BUS_FLUSH_REG: u64 = 0x7_0000;
const TIMER_LO_REG: u64 = 0x9400;
const TIMER_HI_REG: u64 = 0x9410;
const CCSR_BASE: u64 = 0x80_0000;
const RUNLIST_BASE_REG: u64 = 0x2270;
const RUNLIST_SUBMIT_REG: u64 = 0x2274;
const SCHED_DISABLE_REG: u64 = 0x2630;
const TSG_PREEMPT_REG: u64 = 0x2634;
const RUNLIST_PREEMPT_REG: u64 = 0x2638;
const MAX_RUNLISTS: usize = 16;
const RUNLIST_BYTES: u64 = 0x2_0000;

/// Per-TSG runlist tracking entry for clean preemption/teardown without a 64-TSG cap.
#[derive(Clone, Copy)]
pub struct TsgTrack {
    pub tsg_id: u32,
    pub runlist: u8,
}

/// Per-TSG copy of the golden GR MAIN context buffer in VRAM (`_nv033210rm`).
#[derive(Clone, Copy)]
pub struct TsgGrCtx {
    pub active: bool,
    pub group_id: u32,
    pub vram: u64,
}

/// Internal GV100 Copy Engine (`0xC3B5`) channel state for physical-VRAM zero-scrubbing
/// (`NV01_MEMORY_LOCAL_USER` `0x40`) and fast golden GR context cloning.
/// Outcome of an internal GV100 CE scrub/copy request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ScrubCeOutcome {
    /// CE operation completed cleanly.
    Done,
    /// CE scrubber is unavailable (never initialized or cleanly retired); no CE work is in flight,
    /// so PRAMIN fallback is safe where permitted.
    Unavailable,
    /// A timed-out CE operation could not be retired (`TSG_PREEMPT`/runlist `PENDING` or channel
    /// busy/loaded remained set). CE work may still write to VRAM; callers must fail closed and
    /// must not fall back to PRAMIN or publish/reuse the range until retirement succeeds.
    RetirePending,
}

#[derive(Clone, Copy)]
pub struct ScrubCeState {
    pub active: bool,
    pub retire_pending: bool,
    pub inst_vram: u64,
    pub userd_vram: u64,
    pub gpfifo_vram: u64,
    pub pb_vram: u64,
    pub sem_vram: u64,
    pub gp_put: u32,
    pub seq: u32,
}

impl ScrubCeState {
    pub const fn empty() -> Self {
        Self {
            active: false,
            retire_pending: false,
            inst_vram: 0,
            userd_vram: 0,
            gpfifo_vram: 0,
            pb_vram: 0,
            sem_vram: 0,
            gp_put: 0,
            seq: 0,
        }
    }
}

/// One GV100 hardware P2P peer slot (`peer_id` in `0..8`, NVLink HSHUB or PCIe Mailbox).
#[derive(Clone, Copy)]
pub struct P2pPeerSlot {
    pub remote_gpu_id: u32,
    pub remote_peer_id: u8,
    pub refcount: u32,
    pub is_nvlink: bool,
}

impl P2pPeerSlot {
    pub const fn empty() -> Self {
        Self {
            remote_gpu_id: 0,
            remote_peer_id: 0,
            refcount: 0,
            is_nvlink: false,
        }
    }
}

/// Active hardware architecture HAL mode for one `LiveEngine` instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineArchMode {
    Maxwell(ChipId),
    Pascal(ChipId),
    VoltaGv100,
    #[allow(dead_code)]
    GspRm(ArchFamily),
}

impl EngineArchMode {
    pub const fn is_legacy_8b_runlist(self) -> bool {
        matches!(self, Self::Maxwell(_) | Self::Pascal(_))
    }

    pub const fn is_maxwell(self) -> bool {
        matches!(self, Self::Maxwell(_))
    }

    pub const fn is_pascal(self) -> bool {
        matches!(self, Self::Pascal(_))
    }
}

/// Computes `(vram_cursor, vram_floor, video_last)` from the GPU's real hardware usable VRAM
/// (`placement::Placement::usable`, read from `0x100ce0`):
/// - Top 48 MiB (`0x0300_0000`) holds first-open reserved/placement/WPR/PMU surfaces + NVENC ucode.
/// - `[usable - 512 MiB .. usable - 48 MiB)` is the downward `LiveEngine` allocator window.
/// - `[0 .. usable - 512 MiB)` is the RM user video heap.
///
/// On 32 GiB V100 (`0x8_0000_0000`) this yields `(0x7_fd00_0000, 0x7_e000_0000, 0x7_dfff_ffff)`.
/// On 16 GiB V100 (`0x4_0000_0000`) this yields `(0x3_fd00_0000, 0x3_e000_0000, 0x3_dfff_ffff)`.
pub(crate) const fn gv100_vram_window(vram_usable: u64) -> (u64, u64, u64) {
    nv_rs_core::mmu::vram::gv100_vram_window(vram_usable)
}

#[derive(Clone, Copy)]
struct PascalUserdBar1 {
    data: u64,
    bytes: u64,
    previous_block: u32,
    previous_userd: u32,
    programmed_block: u32,
    programmed_userd: u32,
    ready: bool,
}

/// Live hardware state of one initialized GPU behind the RM API node.
pub struct LiveEngine {
    pub active: bool,
    pub gpu_id: u32,
    pub pci: *mut c_void,
    pub arch_mode: EngineArchMode,
    pub bar1_identity_base: u64,
    pub bar1_identity_bytes: u64,
    /// Legacy MMU-v1 BAR1 window (`kbusInitBar1_GM107`, `_nv039462rm`): the instance block
    /// bound at `0x1704`, the 14-bit PDB it points at, the next free BAR1 offset, the end of
    /// the usable aperture, and one 4 KiB small-page table per 64 MiB PDE slot
    /// (nouveau `gf100_vmm_desc_16_12`). Zero when the window was never created.
    pub bar1_v1_inst: u64,
    pub bar1_v1_pdb: u64,
    pub bar1_v1_cursor: u64,
    pub bar1_v1_end: u64,
    pub bar1_v1_pt: [u64; 8],
    pascal_userd_bar1: Option<PascalUserdBar1>,
    pub num_channels: u32,
    /// Top-down internal VRAM allocator (instance blocks, dummy page, runlists).
    pub vram_cursor: u64,
    pub vram_floor: u64,
    /// Freed blocks of the internal arena `(phys, bytes)`, `bytes == 0` empty. Reused
    /// best-fit before the cursor moves; a block at the cursor goes back to it.
    pub vram_free: [(u64, u64); VRAM_FREE_SLOTS],
    pub dummy_page: u64,
    /// Lazily-allocated GV100 MMU v2 root page directory (`PDE3`) for the RM-managed
    /// default VA space (used by `libnvcuvid.so.1` / `libnvidia-encode.so.1` channels).
    pub rm_default_pdb: u64,
    /// True if the most recent failed default-space map could not confirm rollback of written PTEs.
    pub last_map_unconfirmed: bool,
    /// True if the most recent failed default-space map wrote at least one PTE before failing
    /// (even when prefix rollback succeeded and cleared/sparsified those PTEs).
    pub last_map_touched_ptes: bool,
    /// Two alternating runlist VRAM buffers per runlist `[runlist][buf_idx]`.
    pub runlist_bufs: [[u64; 2]; MAX_RUNLISTS],
    pub runlist_flip: [u8; MAX_RUNLISTS],
    pub runlist_pending: [[bool; 2]; MAX_RUNLISTS],
    pub runlist_active: u32,
    pub runlist_write_pos: u32,
    pub runlist_entries: u32,
    /// Active PRAMIN window saved value during `instance_begin`..`instance_end`.
    pub saved_pramin: u32,
    pub pramin_depth: u32,
    /// Base of the preallocated USERD block (0 until the first legacy channel).
    pub userd_prealloc: u64,
    /// Size of the preallocated USERD block in bytes.
    pub userd_bytes: u64,
    /// BAR1 virtual address of the USERD block, as published in `0x2254` (0 when the
    /// block could not be mapped through the legacy BAR1 page table).
    pub userd_bar1_va: u64,
    /// Maxwell: `(va, phys, bytes)` of the golden run's global buffers for UVM spaces.
    pub legacy_globals: [(u64, u64, u64); 3],
    /// Maxwell: shared patch list page `(phys, entries)` (global buffer commit).
    pub legacy_patch: (u64, u32),
    /// Legacy (Kepler..Pascal) engine -> runlist map read from PTOP on first use.
    pub ptop_runlists: Option<nv_rs_core::gpu::ptop_legacy::Runlists>,
    /// FECS-queried context buffer sizes (MAIN, PATCH, PM, etc.).
    pub gr_ctx_sizes: [ContextBuffer; CONTEXT_BUFFERS],
    pub gr_ctx_count: usize,
    /// Backing VRAM physical address of the immutable FECS-saved golden GR context image.
    pub gr_ctx_vram: u64,
    /// Per-TSG copies of the golden GR MAIN context buffer so concurrent processes/contexts
    /// never clobber each other's PGRAPH context state.
    pub tsg_gr_ctxs: KernelVec<TsgGrCtx>,
    /// Backing VRAM physical addresses of the global GR circular buffers
    /// (`BUNDLE_CB`, `PAGEPOOL`, `ATTRIBUTE_CB`) mapped into every GR channel VA space.
    pub bundle_cb_phys: u64,
    pub pagepool_phys: u64,
    pub attrib_cb_phys: u64,
    /// Tracking state for clean preemption/unbind on `deactivate()` (unbounded TSG/ChIDs).
    pub used_runlists: u32,
    pub tracked_tsgs: KernelVec<TsgTrack>,
    pub tracked_channels: KernelVec<u32>,
    /// Storm-guarded PGRAPH-only (`0x1000`) IRQ servicer (armed only when `live_pci_irq=1`).
    pub irq_servicer: StormGuardedServicer,
    pub irq_armed: bool,
    pub irq_handle: *mut c_void,
    pub bound_irq_handle: *mut c_void,
    pub bound_irq_gen: u64,
    /// Internal GV100 Copy Engine (`0xC3B5`) VRAM scrubber & golden-ctx copier channel.
    pub scrub_ce: ScrubCeState,
    /// Packed key of the last GV100 `NV_CE_PCE2LCE_CONFIG(0..8)` map programmed after NVLink training.
    pub ce_pce2lce_key: u64,
    /// BAR1 PDE1 VRAM address & extended directory range `[4..bar1_ext_dir_end)` for cleanup.
    pub bar1_ext_pde1: u64,
    pub bar1_ext_dir_end: u32,
    /// VRAM bytes the extended BAR1 identity window maps from 0 (0: only bar1_bringup's window).
    pub bar1_ext_bytes: u64,
    /// GV100 hardware replayable MMU fault buffer ring (`0x100e38..0x100e48`).
    pub fault_ring: ReplayableFaultRing,
    pub fault_ring_phys: u64,
    pub fault_ring_cpu: *mut c_void,
    pub fault_ring_dev: *mut c_void,
    pub fault_ring_entries: u32,
    /// Persistent kernel UVM CE channel entries per runlist so RM user runlist
    /// rebuilds (`runlist_begin`) preserve stock `nvidia-uvm.ko`'s paging channels.
    pub uvm_rl_entries: [KernelVec<(u16, u16, u64, u64)>; MAX_RUNLISTS],
    /// GV100 hardware PCIe P2P Mailbox / NVLink HSHUB peer table (`0..8`).
    pub p2p_peers: [P2pPeerSlot; 8],
    /// GV100 NVLink 2.0 MINION ready flag, one-time PHY/PLL init flag, and per-link peer topology.
    pub nvlink_ready: bool,
    pub nvlink_phy_init_done: bool,
    pub nvlink_links: [nv_rs_core::gpu::nvlink::NvlinkLiveLinkInfo; 6],
    /// MIG / SMC partition manager (`KMIGMGR`: disabled on GV100/Maxwell/Pascal, enabled on Ampere+).
    pub mig_mgr: KernelMigManager,
    /// Dynamic PMU clock/P-state, power, thermal, and fan control loop state.
    pub clock_perf: ClockPerfTable,
    pub power_policy: PowerPolicyState,
    pub thermal_policy: ThermalPolicyState,
    pub fan_policy: FanPolicyState,
    pub last_pmu_rpc: [u8; 16],
    pub last_throttle: ThermalThrottleLevel,
}

impl LiveEngine {
    pub const fn new() -> Self {
        Self {
            active: false,
            gpu_id: 0,
            pci: core::ptr::null_mut(),
            arch_mode: EngineArchMode::VoltaGv100,
            bar1_identity_base: 0,
            bar1_identity_bytes: 0,
            bar1_v1_inst: 0,
            bar1_v1_pdb: 0,
            bar1_v1_cursor: 0,
            bar1_v1_end: 0,
            bar1_v1_pt: [0; 8],
            pascal_userd_bar1: None,
            num_channels: 0x1000,
            vram_cursor: 0x7_fd00_0000,
            vram_floor: 0x7_e000_0000,
            vram_free: [(0, 0); VRAM_FREE_SLOTS],
            dummy_page: 0,
            rm_default_pdb: 0,
            last_map_unconfirmed: false,
            last_map_touched_ptes: false,
            runlist_bufs: [[0; 2]; MAX_RUNLISTS],
            runlist_flip: [0; MAX_RUNLISTS],
            runlist_pending: [[false; 2]; MAX_RUNLISTS],
            runlist_active: 0,
            runlist_write_pos: 0,
            runlist_entries: 0,
            saved_pramin: 0,
            pramin_depth: 0,
            userd_prealloc: 0,
            userd_bytes: 0,
            userd_bar1_va: 0,
            legacy_globals: [(0, 0, 0); 3],
            legacy_patch: (0, 0),
            ptop_runlists: None,
            gr_ctx_sizes: [ContextBuffer {
                size: 0,
                alignment: 0,
            }; CONTEXT_BUFFERS],
            gr_ctx_count: 0,
            gr_ctx_vram: 0,
            tsg_gr_ctxs: KernelVec::new(),
            bundle_cb_phys: 0,
            pagepool_phys: 0,
            attrib_cb_phys: 0,
            used_runlists: 0,
            tracked_tsgs: KernelVec::new(),
            tracked_channels: KernelVec::new(),
            irq_servicer: StormGuardedServicer::new(PMC_BIT_PGRAPH),
            irq_armed: false,
            irq_handle: core::ptr::null_mut(),
            bound_irq_handle: core::ptr::null_mut(),
            bound_irq_gen: 0,
            scrub_ce: ScrubCeState::empty(),
            ce_pce2lce_key: u64::MAX,
            bar1_ext_pde1: 0,
            bar1_ext_dir_end: 0,
            bar1_ext_bytes: 0,
            fault_ring: ReplayableFaultRing::new(),
            fault_ring_phys: 0,
            fault_ring_cpu: core::ptr::null_mut(),
            fault_ring_dev: core::ptr::null_mut(),
            fault_ring_entries: 0,
            uvm_rl_entries: [const { KernelVec::new() }; MAX_RUNLISTS],
            p2p_peers: [P2pPeerSlot::empty(); 8],
            nvlink_ready: false,
            nvlink_phy_init_done: false,
            nvlink_links: [nv_rs_core::gpu::nvlink::NvlinkLiveLinkInfo {
                active: false,
                remote_gpu_id: 0,
                remote_link: 0,
            }; 6],
            mig_mgr: KernelMigManager::gv100_disabled(),
            clock_perf: ClockPerfTable::gv100_default(),
            power_policy: PowerPolicyState::gv100_default(),
            thermal_policy: ThermalPolicyState::gv100_default(),
            fan_policy: FanPolicyState::passive_board(),
            last_pmu_rpc: [0; 16],
            last_throttle: ThermalThrottleLevel::Nominal,
        }
    }

    fn record_channel(&mut self, channel: u32) {
        if !self.tracked_channels.as_slice().contains(&channel) {
            let _ = self.tracked_channels.push(channel);
        }
    }

    fn record_tsg(&mut self, tsg_id: u32, runlist: u8) {
        for slot in self.tracked_tsgs.iter_mut() {
            if slot.tsg_id == tsg_id {
                slot.runlist = runlist;
                return;
            }
        }
        let _ = self.tracked_tsgs.push(TsgTrack { tsg_id, runlist });
    }

    fn tsg_runlist_of(&self, tsg_id: u32) -> Option<u8> {
        self.tracked_tsgs
            .iter()
            .find(|t| t.tsg_id == tsg_id)
            .map(|t| t.runlist)
    }

    pub fn clear_and_free(&mut self) {
        self.tsg_gr_ctxs.clear_and_free();
        self.tracked_tsgs.clear_and_free();
        self.tracked_channels.clear_and_free();
        for rl in self.uvm_rl_entries.iter_mut() {
            rl.clear_and_free();
        }
    }

    /// Allocates a coherent 16 KiB sysmem ring and enables GV100 replayable MMU fault
    /// buffer queue 1 (`0x100e38..0x100e48`).
    #[inline(never)]
    pub fn enable_replayable_fault_buffer(&mut self) {
        if !self.active || self.pci.is_null() || self.fault_ring.enabled {
            return;
        }
        let mut phys = 0u64;
        let mut cpu: *mut c_void = core::ptr::null_mut();
        let mut dev: *mut c_void = core::ptr::null_mut();
        let mut entries = 0u32;
        if unsafe {
            nv_rs_uvm_alloc_fault_ring(self.gpu_id, &mut phys, &mut cpu, &mut dev, &mut entries)
        } != 0
        {
            return;
        }
        let mut ring = self.fault_ring;
        if ring.enable(self, phys, entries, false).is_ok() {
            self.fault_ring = ring;
            self.fault_ring_phys = phys;
            self.fault_ring_cpu = cpu;
            self.fault_ring_dev = dev;
            self.fault_ring_entries = entries;
            unsafe { nv_rs_uvm_fault_poll_start() };
        } else {
            unsafe { nv_rs_uvm_free_fault_ring(dev, cpu, phys) };
        }
    }

    /// Disables replayable MMU fault buffer queue 1 and frees the ring backing memory.
    #[inline(never)]
    pub fn disable_replayable_fault_buffer(&mut self) {
        unsafe { nv_rs_uvm_fault_poll_stop() };
        if self.arch_mode.is_pascal() && !self.pci.is_null() {
            if let Ok(op) =
                mmu_v2_pascal::fault_intr_mmio(mmu_v2_pascal::PASCAL_FAULT_QUEUE_REPLAYABLE, false)
            {
                self.exec_legacy_mmio(op);
            }
            self.fault_ring.enabled = false;
        } else if self.fault_ring.enabled && !self.pci.is_null() {
            let mut ring = self.fault_ring;
            let _ = ring.disable(self);
            self.fault_ring = ring;
        } else {
            self.fault_ring.enabled = false;
        }
        if !self.fault_ring_cpu.is_null() || !self.fault_ring_dev.is_null() {
            let dev = self.fault_ring_dev;
            let cpu = self.fault_ring_cpu;
            let phys = self.fault_ring_phys;
            self.fault_ring_dev = core::ptr::null_mut();
            self.fault_ring_cpu = core::ptr::null_mut();
            self.fault_ring_phys = 0;
            self.fault_ring_entries = 0;
            unsafe { nv_rs_uvm_free_fault_ring(dev, cpu, phys) };
        }
    }

    /// Services pending GV100 replayable MMU faults from the hardware ring.
    /// Caller must serialize with `nv_rs_uvm_lock`.
    #[inline(never)]
    pub fn service_replayable_faults(
        &mut self,
        mapper: &mut impl FaultPageMapper,
    ) -> Option<ServiceSummary> {
        if !self.active
            || self.pci.is_null()
            || !self.fault_ring.enabled
            || self.fault_ring_cpu.is_null()
            || self.fault_ring_entries == 0
        {
            return None;
        }
        let entries = unsafe {
            core::slice::from_raw_parts_mut(
                self.fault_ring_cpu.cast::<[u32; 8]>(),
                self.fault_ring_entries as usize,
            )
        };
        let mut ring = self.fault_ring;
        let pending = matches!(ring.has_pending_faults(self, entries), Ok(true));
        if !pending {
            self.fault_ring = ring;
            return None;
        }
        let scratch = unsafe { &mut *core::ptr::addr_of_mut!(FAULT_BATCH_SCRATCH) };
        mapper.set_faulting_gpu(self.gpu_id);
        let res = ring.service_batch(self, entries, scratch, mapper).ok();
        self.fault_ring = ring;
        res
    }

    /// Arms storm-guarded PGRAPH-only (`0x1000`) PCI interrupts when `live_pci_irq=1`.
    #[inline(never)]
    pub fn arm_pgraph_irq(&mut self) {
        // with nvdriver's own interrupt service off, the GV100's engine non-stall interrupts still become RM events
        // (ga10x_events.rs) on the GPU's cold IRQ owner
        #[cfg(not(nv_rs_edu_guest))]
        if self.active
            && !self.pci.is_null()
            && !unsafe { nv_rs_live_pci_irq() }
            && self.irq_handle.is_null()
            && matches!(self.arch_mode, EngineArchMode::VoltaGv100)
        {
            let (raw, r#gen) = lookup_cold_irq_handle(self.pci);
            if !raw.is_null()
                && r#gen != 0
                && unsafe { crate::ga10x_events::gv100_alone(raw, self.pci, self.gpu_id) } == 0
            {
                self.irq_handle = raw;
            }
            return;
        }
        if !self.active || self.pci.is_null() || !unsafe { nv_rs_live_pci_irq() } {
            return;
        }
        self.disarm_pgraph_irq();
        let mut servicer = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let _ = StormGuardedServicer::mask_all(self);
        let _ = servicer.thread_service(self);
        self.irq_servicer = servicer;
        if self.irq_servicer.active_mask != 0 && self.irq_servicer.stuck_mask == 0 {
            let (raw, r#gen) = lookup_cold_irq_handle(self.pci);
            if !raw.is_null() && r#gen != 0 {
                let err = if self.bound_irq_handle == raw && self.bound_irq_gen == r#gen {
                    0
                } else if matches!(self.arch_mode, EngineArchMode::VoltaGv100)
                    && cfg!(not(nv_rs_edu_guest))
                {
                    // on a GV100 the GA10x event code's callbacks wrap these and add RM events from the engines'
                    // non-stall interrupts (ga10x_events.rs)
                    #[cfg(not(nv_rs_edu_guest))]
                    {
                        unsafe {
                            crate::ga10x_events::gv100_chain(
                                raw,
                                self.pci,
                                self.gpu_id,
                                &LIVE_IRQ_OPS,
                                (self as *mut Self).cast(),
                            )
                        }
                    }
                    #[cfg(nv_rs_edu_guest)]
                    {
                        unsafe { nv_rs_irq_bind(raw, &LIVE_IRQ_OPS, (self as *mut Self).cast()) }
                    }
                } else {
                    unsafe { nv_rs_irq_bind(raw, &LIVE_IRQ_OPS, (self as *mut Self).cast()) }
                };
                if err == 0 {
                    self.bound_irq_handle = raw;
                    self.bound_irq_gen = r#gen;
                    self.irq_handle = raw;
                    let arm_err = unsafe { nv_rs_irq_arm(raw) };
                    if arm_err != 0 {
                        unsafe { nv_rs_bringup_note(self.pci, NOTE_IRQ_STORM, arm_err as u32) };
                        self.disarm_pgraph_irq();
                    }
                } else {
                    unsafe { nv_rs_bringup_note(self.pci, NOTE_IRQ_STORM, err as u32) };
                }
            }
        } else {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_IRQ_STORM, self.irq_servicer.stuck_mask) };
        }
    }

    /// Disarms all PMC interrupts and quiesces the bound Linux IRQ handle before teardown.
    #[inline(never)]
    pub fn disarm_pgraph_irq(&mut self) {
        if !self.irq_handle.is_null() {
            let handle = self.irq_handle;
            self.irq_handle = core::ptr::null_mut();
            unsafe {
                let _ = nv_rs_irq_quiesce(handle);
            }
        }
        if self.irq_armed && !self.pci.is_null() {
            let _ = StormGuardedServicer::mask_all(self);
        }
        self.irq_armed = false;
    }

    /// Hardirq top-half entry for `StormGuardedServicer` (masks `0x1000` in `0x180`).
    /// Uses `IrqTopIo` (`nv_rs_pci_*_irq`) so hard-IRQ context never acquires `p->access`.
    #[inline(never)]
    pub fn irq_top_half(&mut self) -> bool {
        if !self.irq_armed || self.pci.is_null() {
            return false;
        }
        let mut irq_io = IrqTopIo(self.pci);
        let servicer = self.irq_servicer;
        matches!(servicer.top_half(&mut irq_io), Ok(true))
    }

    /// Threaded bottom-half entry for `StormGuardedServicer` with storm-breaker telemetry.
    #[inline(never)]
    pub fn irq_thread_service(&mut self) {
        if !self.irq_armed || self.pci.is_null() {
            return;
        }
        let mut servicer = self.irq_servicer;
        if let Ok(outcome) = servicer.thread_service(self) {
            self.irq_servicer = servicer;
            if outcome.pgraph_serviced != 0 || outcome.sw_methods_serviced != 0 {
                unsafe { nv_rs_bringup_note(self.pci, NOTE_IRQ_SERVICED, outcome.pgraph_serviced) };
            }
            if outcome.stuck_mask != 0 {
                unsafe { nv_rs_bringup_note(self.pci, NOTE_IRQ_STORM, outcome.stuck_mask) };
                if self.irq_servicer.active_mask == 0 {
                    self.irq_armed = false;
                }
            }
        }
    }

    pub(crate) fn rd32(&self, offset: u64) -> u32 {
        let mut val = 0u32;
        if !self.pci.is_null() {
            unsafe {
                let _ = nv_rs_pci_read32(self.pci, offset, &mut val);
            }
        }
        val
    }

    pub(crate) fn wr32(&self, offset: u64, val: u32) {
        if !self.pci.is_null() {
            unsafe {
                let _ = nv_rs_pci_write32(self.pci, offset, val);
            }
        }
    }

    fn pci_read32_checked(&self, offset: u64) -> Result<u32, NvStatus> {
        if self.pci.is_null() {
            return Err(status::INVALID_STATE);
        }
        let mut val = 0u32;
        if unsafe { nv_rs_pci_read32(self.pci, offset, &mut val) } != 0 {
            return Err(status::INVALID_STATE);
        }
        Ok(val)
    }

    fn pci_write32_checked(&self, offset: u64, val: u32) -> Result<(), NvStatus> {
        if self.pci.is_null() {
            return Err(status::INVALID_STATE);
        }
        if unsafe { nv_rs_pci_write32(self.pci, offset, val) } != 0 {
            return Err(status::INVALID_STATE);
        }
        Ok(())
    }

    fn pramin_read64_checked(&self, phys: u64) -> Result<u64, NvStatus> {
        let _win_guard = PraminWinGuard::acquire();
        let saved = self.pci_read32_checked(PRAMIN_WIN_REG)?;
        if saved == u32::MAX {
            return Err(status::INVALID_STATE);
        }
        let win_lo = (phys >> 16) as u32;
        let win_hi = ((phys + 4) >> 16) as u32;
        let res = (|| {
            self.pci_write32_checked(PRAMIN_WIN_REG, win_lo)?;
            let lo = self.pci_read32_checked(PRAMIN_BASE + (phys & 0xffff))?;
            if win_hi != win_lo {
                self.pci_write32_checked(PRAMIN_WIN_REG, win_hi)?;
            }
            let hi = self.pci_read32_checked(PRAMIN_BASE + ((phys + 4) & 0xffff))?;
            Ok(u64::from(lo) | (u64::from(hi) << 32))
        })();
        let restore = self.pci_write32_checked(PRAMIN_WIN_REG, saved);
        let val = res?;
        restore?;
        Ok(val)
    }

    fn pramin_write64_checked(&self, phys: u64, val: u64) -> Result<(), (NvStatus, bool)> {
        let _win_guard = PraminWinGuard::acquire();
        // Bring-up probe: same PDE960 watchpoint on the checked path.
        let watch = PDE960_WATCH.load(Ordering::Relaxed);
        if watch != 0 && (phys == watch || phys == watch + 4) {
            use core::sync::atomic::{AtomicU32, Ordering};
            static SEEN: AtomicU32 = AtomicU32::new(0);
            if SEEN.fetch_add(1, Ordering::Relaxed) < 32 {
                self.note(0x4d58_0035, phys as u32);
                self.note(0x4d58_0036, val as u32);
            }
        }
        let saved = self
            .pci_read32_checked(PRAMIN_WIN_REG)
            .map_err(|st| (st, false))?;
        if saved == u32::MAX {
            return Err((status::INVALID_STATE, false));
        }
        let win_lo = (phys >> 16) as u32;
        let win_hi = ((phys + 4) >> 16) as u32;
        let mut may_have_stored = false;
        let res = (|| {
            self.pci_write32_checked(PRAMIN_WIN_REG, win_lo)?;
            may_have_stored = true;
            self.pci_write32_checked(PRAMIN_BASE + (phys & 0xffff), val as u32)?;
            if win_hi != win_lo {
                self.pci_write32_checked(PRAMIN_WIN_REG, win_hi)?;
            }
            self.pci_write32_checked(PRAMIN_BASE + ((phys + 4) & 0xffff), (val >> 32) as u32)
        })();
        let restore = self.pci_write32_checked(PRAMIN_WIN_REG, saved);
        if let Err(st) = res {
            return Err((st, may_have_stored));
        }
        restore.map_err(|st| (st, true))
    }

    fn pramin_zero_checked(&self, phys: u64, bytes: u64) -> Result<(), NvStatus> {
        let _win_guard = PraminWinGuard::acquire();
        let saved = self.pci_read32_checked(PRAMIN_WIN_REG)?;
        if saved == u32::MAX {
            return Err(status::INVALID_STATE);
        }
        let res = (|| {
            let mut off = 0u64;
            let mut cur_win = u32::MAX;
            while off < bytes {
                let addr = phys + off;
                let win = (addr >> 16) as u32;
                if win != cur_win {
                    self.pci_write32_checked(PRAMIN_WIN_REG, win)?;
                    cur_win = win;
                }
                self.pci_write32_checked(PRAMIN_BASE + (addr & 0xffff), 0)?;
                off += 4;
            }
            Ok(())
        })();
        let restore = self.pci_write32_checked(PRAMIN_WIN_REG, saved);
        res?;
        restore
    }

    fn alloc_vram(&mut self, bytes: u64, align: u64) -> Option<u64> {
        let align = align.max(0x1000);
        let need = bytes.checked_add(0xfff)? & !0xfff;
        // Best fit among freed blocks with a suitable start.
        let mut best: Option<usize> = None;
        for (i, &(phys, size)) in self.vram_free.iter().enumerate() {
            if size >= need
                && phys & (align - 1) == 0
                && best.is_none_or(|b| size < self.vram_free[b].1)
            {
                best = Some(i);
            }
        }
        if let Some(i) = best {
            let (phys, size) = self.vram_free[i];
            self.vram_free[i] = if size == need {
                (0, 0)
            } else {
                (phys + need, size - need)
            };
            return Some(phys);
        }
        let next = self.vram_cursor.checked_sub(need)? & !(align - 1);
        if next < self.vram_floor {
            return None;
        }
        self.vram_cursor = next;
        Some(next)
    }

    /// Empties the arena free list without a memset (kernel gate: no GOT memset).
    fn clear_vram_free(&mut self) {
        let mut i = 0usize;
        while i < VRAM_FREE_SLOTS {
            self.vram_free[i] = core::hint::black_box((0, 0));
            i += 1;
        }
    }

    /// Returns a block of the internal arena. At the cursor it goes straight back (with
    /// any freed blocks it then touches); otherwise it is merged with a neighbour or
    /// kept in `vram_free` (dropped, i.e. leaked as before, when the table is full).
    pub fn free_vram(&mut self, phys: u64, bytes: u64) {
        let Some(size) = bytes.checked_add(0xfff).map(|b| b & !0xfff) else {
            return;
        };
        if size == 0 || phys < self.vram_floor {
            return;
        }
        let (mut phys, mut size) = (phys, size);
        // Merge with neighbours already in the table.
        loop {
            let mut merged = false;
            for slot in self.vram_free.iter_mut() {
                if slot.1 == 0 {
                    continue;
                }
                if slot.0 + slot.1 == phys {
                    phys = slot.0;
                    size += slot.1;
                    *slot = (0, 0);
                    merged = true;
                } else if phys + size == slot.0 {
                    size += slot.1;
                    *slot = (0, 0);
                    merged = true;
                }
            }
            if !merged {
                break;
            }
        }
        if phys == self.vram_cursor {
            self.vram_cursor += size;
            return;
        }
        if let Some(slot) = self.vram_free.iter_mut().find(|s| s.1 == 0) {
            *slot = (phys, size);
        }
    }

    fn pramin_write32(&self, phys: u64, val: u32) {
        // Bring-up probe: watchpoint on the main-ctx PDE slot (set at promote) —
        // catches host writers zeroing it. Address is dynamic (PD base varies).
        let watch = PDE960_WATCH.load(Ordering::Relaxed);
        if watch != 0 && (phys == watch || phys == watch + 4) {
            use core::sync::atomic::{AtomicU32, Ordering};
            static SEEN: AtomicU32 = AtomicU32::new(0);
            if SEEN.fetch_add(1, Ordering::Relaxed) < 32 {
                self.note(0x4d58_0035, phys as u32);
                self.note(0x4d58_0036, val);
            }
        }
        let _win_guard = PraminWinGuard::acquire();
        let saved = self.rd32(PRAMIN_WIN_REG);
        self.wr32(PRAMIN_WIN_REG, (phys >> 16) as u32);
        self.wr32(PRAMIN_BASE + (phys & 0xffff), val);
        self.wr32(PRAMIN_WIN_REG, saved);
    }

    fn pramin_read32(&self, phys: u64) -> u32 {
        let _win_guard = PraminWinGuard::acquire();
        let saved = self.rd32(PRAMIN_WIN_REG);
        self.wr32(PRAMIN_WIN_REG, (phys >> 16) as u32);
        let val = self.rd32(PRAMIN_BASE + (phys & 0xffff));
        self.wr32(PRAMIN_WIN_REG, saved);
        val
    }

    fn pramin_zero(&self, phys: u64, bytes: u64) {
        // Bring-up probe: zero-range overlapping the watched PDE slot?
        let watch = PDE960_WATCH.load(Ordering::Relaxed);
        if watch != 0 && phys < watch + 8 && phys + bytes > watch {
            use core::sync::atomic::{AtomicU32, Ordering};
            static SEEN: AtomicU32 = AtomicU32::new(0);
            if SEEN.fetch_add(1, Ordering::Relaxed) < 16 {
                self.note(0x4d58_0038, phys as u32);
                self.note(0x4d58_0039, bytes as u32);
            }
        }
        let _win_guard = PraminWinGuard::acquire();
        let saved = self.rd32(PRAMIN_WIN_REG);
        let mut off = 0u64;
        let mut cur_win = u32::MAX;
        while off < bytes {
            let addr = phys + off;
            let win = (addr >> 16) as u32;
            if win != cur_win {
                self.wr32(PRAMIN_WIN_REG, win);
                cur_win = win;
            }
            self.wr32(PRAMIN_BASE + (addr & 0xffff), 0);
            off += 4;
        }
        self.wr32(PRAMIN_WIN_REG, saved);
    }

    fn pramin_write64(&self, phys: u64, val: u64) {
        self.note_pde_hole(phys, val);
        self.pramin_write32(phys, val as u32);
        self.pramin_write32(phys + 4, (val >> 32) as u32);
    }

    /// Bring-up diagnostic: a 64-bit PRAMIN store whose value decodes as a PTE pointing at a
    /// physical page in the e820-reserved window `[0xe000_0000, 0x1_0000_0000)` (neither VRAM
    /// below the 3584 MiB limit nor host RAM on this board) cannot be a legal mapping. Both
    /// PTE layouts are checked: MMU v1 (sysmem aperture bits 34:33, address bits 31:4) and
    /// MMU v2 (aperture bits 2:1, address bits 53:8). Notes the target address and the raw
    /// value for the first 16 hits, then only counts.
    fn note_pde_hole(&self, phys: u64, val: u64) {
        use core::sync::atomic::{AtomicU32, Ordering};
        static EVENTS: AtomicU32 = AtomicU32::new(0);
        if val & 1 == 0 {
            return;
        }
        // v1: phys[39:12] in bits 31:4 (sys), aperture bits 34:33; v2: phys bits 53:12 at
        // bits 53:8, aperture bits 2:1.
        let v1_pfn = (val & 0xffff_fff0) >> 4;
        let v2_pfn = (val >> 20) & 0x1f_ffff;
        let in_hole = |pfn: u64| (0xe_0000..0x10_0000).contains(&pfn);
        let v2_sys = (val >> 1) & 3 == 2;
        if !(in_hole(v1_pfn) || (v2_sys && in_hole(v2_pfn))) {
            return;
        }
        let event = EVENTS.fetch_add(1, Ordering::Relaxed);
        if event >= 16 {
            return;
        }
        self.note(0x4d58_0e00, phys as u32);
        self.note(0x4d58_0e01, (phys >> 32) as u32);
        self.note(0x4d58_0e02, val as u32);
        self.note(0x4d58_0e03, (val >> 32) as u32);
        self.note(0x4d58_0e04, event);
    }

    /// One 64-bit VRAM read through the PRAMIN window, as two 32-bit reads.
    fn pramin_peek64(&self, phys: u64) -> u64 {
        let lo = u64::from(self.pramin_read32(phys));
        lo | (u64::from(self.pramin_read32(phys + 4)) << 32)
    }

    /// Diagnostic: walk the page directory at `pdb_phys` for `va` with the MMU-v1 64 KiB
    /// format and note the raw PDE, the raw small PTE and the decoded physical page.
    ///
    /// Read-only (PRAMIN's window register is saved and restored). Note ids, all offsets
    /// from `id`: `+0/+1` raw PDE, `+2` packed `ap_big | ap_small<<4 | size<<8 |
    /// vol_big<<12 | vol_small<<13`, `+3/+4` small PT physical address, `+5/+6` raw small
    /// PTE, `+7` decoded PTE page low, `+8` decoded PTE page high, `+9` packed
    /// `valid | aperture<<4 | kind<<8 | read_only<<16 | privilege<<17 | lock<<18`.
    #[inline(never)]
    fn note_va_walk(&self, id: u32, pdb_phys: u64, va: u64) {
        let Ok(walk) = mmu_v1::walk_va(va, 16) else {
            return;
        };
        let pde_addr = pdb_phys + 8 * u64::from(walk.pde_index);
        let raw_pde = self.pramin_peek64(pde_addr);
        if id == 0x4d58_08c0 {
            // Cross-check with the checked read path (window-race detector).
            let chk = self.pramin_read64_checked(pde_addr).unwrap_or(u64::MAX);
            self.note(id + 0x40, chk as u32);
            self.note(id + 0x41, (chk >> 32) as u32);
        }
        let dec = mmu_v1::decode_pde_multi(raw_pde);
        self.note(id, raw_pde as u32);
        self.note(id + 1, (raw_pde >> 32) as u32);
        self.note(
            id + 2,
            (dec.aperture_big as u32)
                | ((dec.aperture_small as u32) << 4)
                | ((dec.size as u32) << 8)
                | ((dec.vol_big as u32) << 12)
                | ((dec.vol_small as u32) << 13),
        );
        self.note(id + 3, dec.addr_small as u32);
        self.note(id + 4, (dec.addr_small >> 32) as u32);
        if dec.addr_small == 0 {
            return;
        }
        let pte_addr = dec.addr_small + 8 * u64::from(walk.small_pte_index);
        let raw_pte = self.pramin_peek64(pte_addr);
        let pte = mmu_v1::decode_pte(raw_pte);
        self.note(id + 5, raw_pte as u32);
        self.note(id + 6, (raw_pte >> 32) as u32);
        self.note(id + 7, pte.phys_addr as u32);
        self.note(id + 8, (pte.phys_addr >> 32) as u32);
        self.note(
            id + 9,
            (pte.valid as u32)
                | ((pte.aperture as u32) << 4)
                | ((pte.kind as u32) << 8)
                | ((pte.read_only as u32) << 16)
                | ((pte.privilege as u32) << 17)
                | ((pte.lock as u32) << 18)
                | ((pte.write_disable as u32) << 19)
                | ((pte.read_disable as u32) << 20),
        );
    }

    /// Copies `bytes` (4-byte aligned) of VRAM from `src` to `dst` via the BAR0 PRAMIN
    /// window in 256-byte chunks to minimize window switches while keeping stack tiny.
    #[inline(never)]
    fn pramin_copy(&self, dst: u64, src: u64, bytes: u64) {
        let _win_guard = PraminWinGuard::acquire();
        let saved = self.rd32(PRAMIN_WIN_REG);
        let mut buf = [core::mem::MaybeUninit::<u32>::uninit(); 64];
        let mut off = 0u64;
        while off < bytes {
            let chunk = ((bytes - off) / 4).min(64) as usize;
            let mut cur_win = u32::MAX;
            for (i, slot) in buf.iter_mut().take(chunk).enumerate() {
                let addr = src + off + (i as u64) * 4;
                let win = (addr >> 16) as u32;
                if win != cur_win {
                    self.wr32(PRAMIN_WIN_REG, win);
                    cur_win = win;
                }
                slot.write(self.rd32(PRAMIN_BASE + (addr & 0xffff)));
            }
            cur_win = u32::MAX;
            for (i, slot) in buf.iter().take(chunk).enumerate() {
                let addr = dst + off + (i as u64) * 4;
                let win = (addr >> 16) as u32;
                if win != cur_win {
                    self.wr32(PRAMIN_WIN_REG, win);
                    cur_win = win;
                }
                self.wr32(PRAMIN_BASE + (addr & 0xffff), unsafe { slot.assume_init() });
            }
            off += (chunk as u64) * 4;
        }
        self.wr32(PRAMIN_WIN_REG, saved);
    }

    /// Maps a contiguous VRAM range `[phys_base, phys_base + bytes)` at `va_base`
    /// (must lie within the single 512 MiB PDE0 window starting at `0x1_0000_0000`)
    /// using 4 KiB V2 PTEs.
    fn map_v2_range_in_pde0(
        &mut self,
        pde0: u64,
        va_base: u64,
        phys_base: u64,
        bytes: u64,
    ) -> Option<()> {
        let total_pages = bytes.div_ceil(0x1000);
        let mut mapped = 0u64;
        while mapped < total_pages {
            let va = va_base + mapped * 0x1000;
            let slot = (va >> 21) & 0xff;
            let pte_start = (va >> 12) & 0x1ff;
            let chunk = (512 - pte_start).min(total_pages - mapped);
            // Reuse existing PTE4K table for this PDE0 slot if already allocated.
            let pde0_entry_addr = pde0 + slot * 16 + 8;
            let existing = u64::from(self.pramin_read32(pde0_entry_addr))
                | (u64::from(self.pramin_read32(pde0_entry_addr + 4)) << 32);
            let pte4k = if (existing & 0x3) == 2 {
                (existing >> 8) << 12
            } else {
                let page = self.alloc_vram(0x1000, 0x1000)?;
                self.pramin_zero(page, 0x1000);
                self.pramin_write64(pde0_entry_addr, ((page >> 12) << 8) | 2);
                page
            };
            for i in 0..chunk {
                let phys = phys_base + (mapped + i) * 0x1000;
                self.pramin_write64(pte4k + (pte_start + i) * 8, ((phys >> 12) << 8) | 1);
            }
            mapped += chunk;
        }
        Some(())
    }

    /// Legacy MMU-v1 page-tree constants: nouveau `gf100_vmm_desc_16_12` gives a 14-bit PGD
    /// (16384 8-byte entries = 128 KiB, 64 MiB per slot) and a 14-bit SPT (16384 4 KiB
    /// entries = 128 KiB).
    pub const BAR1_V1_PDB_BYTES: u64 = 0x2_0000;
    pub const BAR1_V1_PT_BYTES: u64 = 0x2_0000;

    /// Builds the legacy BAR1 page table and binds it: stock `kbusInitBar1_GM107`
    /// (`_nv039462rm`), nouveau `gf100_bar_bar1_init` + `gm107_bar_bar1_wait`. Allocates the
    /// instance block and the PDB from the internal arena, writes the instance PDB words
    /// (`_nv040835rm` / `_nv040836rm` / `_nv040839rm`), binds `0x1704` and polls `0x1710`
    /// until bits 1:0 clear. Returns false when the bind does not complete.
    #[inline(never)]
    pub fn legacy_bar1_init(&mut self, aperture: u64) -> bool {
        if self.bar1_v1_inst != 0 {
            return true;
        }
        let EngineArchMode::Maxwell(chip) = self.arch_mode else {
            return false;
        };
        if !self.active || self.pci.is_null() || aperture < 0x10_0000 {
            return false;
        }
        let Some(pdb) = self.alloc_vram(Self::BAR1_V1_PDB_BYTES, 0x1000) else {
            return false;
        };
        self.pramin_zero(pdb, Self::BAR1_V1_PDB_BYTES);
        let Some(inst) = self.alloc_vram(0x1000, 0x1000) else {
            return false;
        };
        self.pramin_zero(inst, 0x1000);
        let words = mmu_v1::encode_inst_pdb(
            chip,
            pdb,
            mmu_v1::PdeAperture::VideoMemory,
            false,
            true,
            0,
            aperture - 1,
        );
        self.pramin_write64(
            inst + 0x200,
            u64::from(words.word_200) | (u64::from(words.word_204) << 32),
        );
        self.pramin_write64(inst + 0x208, words.va_limit_208);
        self.flush_bus();
        self.wr32(0x1704, 0x8000_0000 | ((inst >> 12) as u32));
        let mut bound = false;
        for _ in 0..10_000 {
            if self.rd32(0x1710) & 0x3 == 0 {
                bound = true;
                break;
            }
        }
        if !bound {
            self.note(0x4d58_0075, self.rd32(0x1710));
            return false;
        }
        self.bar1_v1_inst = inst;
        self.bar1_v1_pdb = pdb;
        self.bar1_v1_cursor = 0x8_0000;
        self.bar1_v1_end = (aperture - 0x1000) & !0xfff;
        self.note(0x4d58_0070, (inst >> 12) as u32);
        self.note(0x4d58_0071, (pdb >> 12) as u32);
        self.note(0x4d58_0072, ((aperture - 0x1000) >> 12) as u32);
        true
    }

    /// Maps `bytes` of VRAM at `phys` into the legacy BAR1 window and returns its BAR1
    /// offset. 4 KiB pages through `_nv040765rm` dual PDEs and `_nv040752rm` PTEs, the same
    /// walk (`mmu_v1::walk_va` with 64 KiB big pages) the golden context's VA space uses.
    #[inline(never)]
    pub fn legacy_bar1_map_vram(&mut self, phys: u64, bytes: u64, read_only: bool) -> Option<u64> {
        self.note(0x4d58_0086, (self.bar1_v1_cursor >> 12) as u32);
        if self.bar1_v1_inst == 0 || bytes == 0 || !self.active {
            self.note(
                0x4d58_0087,
                if self.bar1_v1_inst == 0 {
                    1
                } else if bytes == 0 {
                    2
                } else {
                    3
                },
            );
            return None;
        }
        let pages = bytes.div_ceil(0x1000);
        let span = pages.checked_mul(0x1000)?;
        let va = self.bar1_v1_cursor.checked_add(0xfff)? & !0xfff;
        if va.checked_add(span)? > self.bar1_v1_end {
            self.note(0x4d58_0087, 4);
            self.note(0x4d58_0076, (va >> 12) as u32);
            return None;
        }
        for page in 0..pages {
            let page_va = va + page * 0x1000;
            let walk = match mmu_v1::walk_va(page_va, 16) {
                Ok(walk) => walk,
                Err(_) => {
                    self.note(0x4d58_0087, 5);
                    return None;
                }
            };
            let pde = walk.pde_index as usize;
            if pde >= self.bar1_v1_pt.len() {
                self.note(0x4d58_0087, 6);
                return None;
            }
            let pt = if self.bar1_v1_pt[pde] != 0 {
                self.bar1_v1_pt[pde]
            } else {
                let Some(pt) = self.alloc_vram(Self::BAR1_V1_PT_BYTES, 0x1000) else {
                    self.note(0x4d58_0087, 7);
                    return None;
                };
                self.pramin_zero(pt, Self::BAR1_V1_PT_BYTES);
                self.pramin_write64(
                    self.bar1_v1_pdb + pde as u64 * 8,
                    mmu_v1::encode_pde_multi(mmu_v1::PdeMultiParams {
                        aperture_big: mmu_v1::PdeAperture::VideoMemory,
                        size: mmu_v1::PdeSize::Full,
                        addr_big: 0,
                        vol_big: false,
                        aperture_small: mmu_v1::PdeAperture::VideoMemory,
                        vol_small: false,
                        addr_small: pt,
                    }),
                );
                self.bar1_v1_pt[pde] = pt;
                pt
            };
            let pte = mmu_v1::encode_pte(mmu_v1::PteParams {
                valid: true,
                privilege: false,
                read_only,
                encrypted: false,
                phys_addr: phys + page * 0x1000,
                peer_id: 0,
                volatile: false,
                aperture: mmu_v1::PteAperture::VideoMemory,
                lock: false,
                kind: mmu_v1::NV_MMU_PTE_KIND_PITCH,
                comptagline: 0,
                read_disable: false,
                write_disable: false,
            });
            self.pramin_write64(pt + u64::from(walk.small_pte_index) * 8, pte);
        }
        self.flush_bus();
        if !self.flush_tlb(self.bar1_v1_pdb) {
            self.note(0x4d58_0087, 8);
            return None;
        }
        self.bar1_v1_cursor = va + span;
        self.note(0x4d58_0087, 9);
        Some(va)
    }

    /// Allocates a live page directory in VRAM:
    /// - Maxwell (`GM107`–`GM206`): 2-level MMU v1 PDE table (`mmu_v1`).
    /// - Pascal (`GP100`–`GP108`) & Volta (`GV100`): 5-level MMU v2 page directory.
    #[inline(never)]
    pub fn uvm_create_vas(&mut self) -> Option<(u64, u64)> {
        if !self.active || self.pci.is_null() {
            return None;
        }
        if self.arch_mode.is_maxwell() {
            // Maxwell MMU v1: 2-level 40-bit VA, 8-byte dual PDE table (16 KiB = 2048 PDEs).
            let pde = self.alloc_vram(0x4000, 0x1000)?;
            self.pramin_zero(pde, 0x4000);
            self.flush_bus();
            return Some((pde, pde));
        }
        let pde3 = self.alloc_vram(0x1000, 0x1000)?;
        let pde2 = self.alloc_vram(0x1000, 0x1000)?;
        let pde1 = self.alloc_vram(0x1000, 0x1000)?;
        let pde0 = self.alloc_vram(0x2000, 0x1000)?;
        self.pramin_zero(pde3, 0x1000);
        self.pramin_zero(pde2, 0x1000);
        self.pramin_zero(pde1, 0x1000);
        self.pramin_zero(pde0, 0x2000);
        // VA 0x1_0000_0000: pde3_idx=0, pde2_idx=0, pde1_idx=8.
        self.pramin_write64(pde3, ((pde2 >> 12) << 8) | 2);
        self.pramin_write64(pde2, ((pde1 >> 12) << 8) | 2);
        self.pramin_write64(pde1 + 8 * 8, ((pde0 >> 12) << 8) | 2);
        self.flush_bus();
        Some((pde3, pde0))
    }

    /// Maps a contiguous 4 KiB-aligned sysmem or VRAM range into a UVM VA space
    /// (MMU v1 2-level on Maxwell, MMU v2 5-level on Pascal/Volta) and invalidates the MMU TLB.
    #[inline(never)]
    pub fn uvm_map_range(
        &mut self,
        pde3: u64,
        pde0: u64,
        va_base: u64,
        phys_base: u64,
        bytes: u64,
        is_video: bool,
    ) -> Option<()> {
        if !self.active || self.pci.is_null() || pde3 == 0 || pde0 == 0 || bytes == 0 {
            return None;
        }
        if self.arch_mode.is_maxwell() {
            let total_pages = bytes.div_ceil(0x1000);
            for p in 0..total_pages {
                let va = va_base + p * 0x1000;
                let walk = mmu_v1::walk_va(va, 16).ok()?;
                let pde_addr = pde3 + u64::from(walk.pde_index) * 8;
                let raw_pde = u64::from(self.pramin_read32(pde_addr))
                    | (u64::from(self.pramin_read32(pde_addr + 4)) << 32);
                let dec = mmu_v1::decode_pde_multi(raw_pde);
                let pt_small = if dec.aperture_small == mmu_v1::PdeAperture::VideoMemory
                    && dec.addr_small != 0
                {
                    dec.addr_small
                } else {
                    // 16384 4K PTEs per 64M PDE = 128 KiB small PT (Full).
                    let Some(pt) = self.alloc_vram(0x2_0000, 0x1000) else {
                        self.note(0x4d58_001a, 1);
                        return None;
                    };
                    self.pramin_zero(pt, 0x2_0000);
                    let mut next = dec;
                    next.aperture_small = mmu_v1::PdeAperture::VideoMemory;
                    next.addr_small = pt;
                    next.vol_small = false;
                    self.pramin_write64(pde_addr, mmu_v1::encode_pde_multi(next));
                    pt
                };
                // Bring-up diagnostic: raw phys in the e820 hole window or above 4 GiB
                // cannot survive the v1 PTE's 28-bit PFN mask (uvm_map_range site).
                if !is_video && phys_base + p * 0x1000 >= 0xe000_0000 {
                    use core::sync::atomic::{AtomicU32, Ordering};
                    static SEEN: AtomicU32 = AtomicU32::new(0);
                    if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
                        let raw = phys_base + p * 0x1000;
                        self.note(0x4d58_0f10, raw as u32);
                        self.note(0x4d58_0f11, (raw >> 32) as u32);
                        self.note(0x4d58_0f12, va as u32);
                        self.note(0x4d58_0f13, (va >> 32) as u32);
                    }
                }
                let pte = mmu_v1::encode_pte(mmu_v1::PteParams {
                    valid: true,
                    privilege: false,
                    read_only: false,
                    encrypted: false,
                    phys_addr: phys_base + p * 0x1000,
                    peer_id: 0,
                    volatile: !is_video,
                    aperture: if is_video {
                        mmu_v1::PteAperture::VideoMemory
                    } else {
                        mmu_v1::PteAperture::SysMemCoh
                    },
                    lock: false,
                    kind: mmu_v1::NV_MMU_PTE_KIND_PITCH,
                    comptagline: 0,
                    read_disable: false,
                    write_disable: false,
                });
                self.pramin_write64(pt_small + u64::from(walk.small_pte_index) * 8, pte);
            }
            // Probe45 (2026-12-23): populate big PTEs mirroring the small
            // mappings. PDE960's big half was valid-but-empty (table allocated
            // by the tree, never written); any fetch path preferring the big
            // half reads phys 0. Write per-64K big PTEs for the same span.
            {
                let end_va = va_base + bytes;
                let mut chunk_va = va_base & !0xffffu64; // Probe46: include first chunk
                while chunk_va < end_va {
                    let Ok(walk) = mmu_v1::walk_va(chunk_va, 16) else {
                        break;
                    };
                    let pde_addr = pde3 + u64::from(walk.pde_index) * 8;
                    let raw_pde = u64::from(self.pramin_read32(pde_addr))
                        | (u64::from(self.pramin_read32(pde_addr + 4)) << 32);
                    let dec = mmu_v1::decode_pde_multi(raw_pde);
                    let pt_big = if dec.aperture_big == mmu_v1::PdeAperture::VideoMemory
                        && dec.addr_big != 0
                    {
                        dec.addr_big
                    } else {
                        let Some(pt) = self.alloc_vram(0x2000, 0x1000) else {
                            return None;
                        };
                        self.pramin_zero(pt, 0x2000);
                        let mut next = dec;
                        next.aperture_big = mmu_v1::PdeAperture::VideoMemory;
                        next.addr_big = pt;
                        next.vol_big = true;
                        self.pramin_write64(pde_addr, mmu_v1::encode_pde_multi(next));
                        pt
                    };
                    let pte = mmu_v1::encode_pte(mmu_v1::PteParams {
                        valid: true,
                        privilege: false,
                        read_only: false,
                        encrypted: false,
                        phys_addr: phys_base + (chunk_va - va_base),
                        peer_id: 0,
                        volatile: !is_video,
                        aperture: if is_video {
                            mmu_v1::PteAperture::VideoMemory
                        } else {
                            mmu_v1::PteAperture::SysMemCoh
                        },
                        lock: false,
                        kind: mmu_v1::NV_MMU_PTE_KIND_PITCH,
                        comptagline: 0,
                        read_disable: false,
                        write_disable: false,
                    });
                    let big_idx = u64::from((chunk_va >> 16) & 0x3ff);
                    self.pramin_write64(pt_big + big_idx * 8, pte);
                    chunk_va += 0x1_0000;
                }
            }
            self.flush_bus();
            if !self.flush_tlb(pde3) {
                return None;
            }
            return Some(());
        }
        // PTE flags: VALID=1, VID=0<<1 or SYS_COH=2<<1, VOL=1<<3 for sysmem.
        let pte_flags: u64 = if is_video { 0x01 } else { 0x0d };
        let total_pages = bytes.div_ceil(0x1000);
        let mut mapped = 0u64;
        while mapped < total_pages {
            let va = va_base + mapped * 0x1000;
            let slot = (va >> 21) & 0xff;
            let pte_start = (va >> 12) & 0x1ff;
            let chunk = (512 - pte_start).min(total_pages - mapped);
            let pde0_entry_addr = pde0 + slot * 16 + 8;
            let existing = u64::from(self.pramin_read32(pde0_entry_addr))
                | (u64::from(self.pramin_read32(pde0_entry_addr + 4)) << 32);
            let pte4k = if (existing & 0x3) == 2 {
                (existing >> 8) << 12
            } else {
                let page = self.alloc_vram(0x1000, 0x1000)?;
                self.pramin_zero(page, 0x1000);
                self.pramin_write64(pde0_entry_addr, ((page >> 12) << 8) | 2);
                page
            };
            for i in 0..chunk {
                let phys = phys_base + (mapped + i) * 0x1000;
                self.pramin_write64(pte4k + (pte_start + i) * 8, ((phys >> 12) << 8) | pte_flags);
            }
            mapped += chunk;
        }
        self.flush_bus();
        if !self.flush_tlb(pde3) {
            // Best-effort clear of written PTEs before reporting TLB flush failure.
            let mut cleared = 0u64;
            while cleared < total_pages {
                let va = va_base + cleared * 0x1000;
                let slot = (va >> 21) & 0xff;
                let pte_start = (va >> 12) & 0x1ff;
                let chunk = (512 - pte_start).min(total_pages - cleared);
                let pde0_entry_addr = pde0 + slot * 16 + 8;
                let existing = u64::from(self.pramin_read32(pde0_entry_addr))
                    | (u64::from(self.pramin_read32(pde0_entry_addr + 4)) << 32);
                if (existing & 0x3) == 2 {
                    let pte4k = (existing >> 8) << 12;
                    for i in 0..chunk {
                        self.pramin_write64(pte4k + (pte_start + i) * 8, 0);
                    }
                }
                cleared += chunk;
            }
            return None;
        }
        Some(())
    }

    /// Maps an arbitrary list of 4 KiB sysmem physical page addresses (`page_phys`)
    /// into a UVM VA space's `pde0` and invalidates the GV100 MMU TLB for `pde3`.
    #[inline(never)]
    pub fn uvm_map_pages(
        &mut self,
        pde3: u64,
        pde0: u64,
        va_base: u64,
        page_phys: &[u64],
    ) -> Option<()> {
        if !self.active || self.pci.is_null() || pde3 == 0 || pde0 == 0 || page_phys.is_empty() {
            return None;
        }
        // PTE flags: VALID=1 | SYS_COH=2<<1 | VOL=1<<3 = 0x0d.
        let pte_flags: u64 = 0x0d;
        let total_pages = page_phys.len() as u64;
        let mut mapped = 0u64;
        while mapped < total_pages {
            let va = va_base + mapped * 0x1000;
            let slot = (va >> 21) & 0xff;
            let pte_start = (va >> 12) & 0x1ff;
            let chunk = (512 - pte_start).min(total_pages - mapped);
            let pde0_entry_addr = pde0 + slot * 16 + 8;
            let existing = u64::from(self.pramin_read32(pde0_entry_addr))
                | (u64::from(self.pramin_read32(pde0_entry_addr + 4)) << 32);
            let pte4k = if (existing & 0x3) == 2 {
                (existing >> 8) << 12
            } else {
                let page = self.alloc_vram(0x1000, 0x1000)?;
                self.pramin_zero(page, 0x1000);
                self.pramin_write64(pde0_entry_addr, ((page >> 12) << 8) | 2);
                page
            };
            for i in 0..chunk {
                let phys = page_phys[(mapped + i) as usize];
                self.pramin_write64(pte4k + (pte_start + i) * 8, ((phys >> 12) << 8) | pte_flags);
            }
            mapped += chunk;
        }
        self.flush_bus();
        if !self.flush_tlb(pde3) {
            // Best-effort clear of written PTEs before reporting TLB flush failure.
            let mut cleared = 0u64;
            while cleared < total_pages {
                let va = va_base + cleared * 0x1000;
                let slot = (va >> 21) & 0xff;
                let pte_start = (va >> 12) & 0x1ff;
                let chunk = (512 - pte_start).min(total_pages - cleared);
                let pde0_entry_addr = pde0 + slot * 16 + 8;
                let existing = u64::from(self.pramin_read32(pde0_entry_addr))
                    | (u64::from(self.pramin_read32(pde0_entry_addr + 4)) << 32);
                if (existing & 0x3) == 2 {
                    let pte4k = (existing >> 8) << 12;
                    for i in 0..chunk {
                        self.pramin_write64(pte4k + (pte_start + i) * 8, 0);
                    }
                }
                cleared += chunk;
            }
            return None;
        }
        Some(())
    }

    /// Lazily allocates the GV100 MMU v2 `PDE3` root page directory for the RM-managed
    /// default VA space (used by `libnvcuvid.so.1` / `libnvidia-encode.so.1` channels).
    #[inline(never)]
    pub fn ensure_rm_default_pdb(&mut self) -> Option<u64> {
        if !self.active || self.pci.is_null() {
            return None;
        }
        if self.rm_default_pdb == 0 {
            let saved_cursor = self.vram_cursor;
            let pde3 = self.alloc_vram(0x1000, 0x1000)?;
            if self.pramin_zero_checked(pde3, 0x1000).is_err() || self.flush_bus_checked().is_err()
            {
                self.vram_cursor = saved_cursor;
                return None;
            }
            self.rm_default_pdb = pde3;
        }
        Some(self.rm_default_pdb)
    }

    /// Walks (allocating intermediate tables in VRAM as needed) the 5-level GV100 MMU v2
    /// page table from `pde3` to the 4 KiB PTE table covering `va`, propagating PCI/PRAMIN errors.
    #[inline(never)]
    fn walk_or_alloc_v2_pte4k_checked(&mut self, pde3: u64, va: u64) -> Result<u64, NvStatus> {
        let mut read_or_alloc = |entry_addr: u64, bytes: u64| -> Result<u64, NvStatus> {
            let existing = self.pramin_read64_checked(entry_addr)?;
            if existing == u64::MAX {
                return Err(status::INVALID_STATE);
            }
            if (existing & 0x3) == 2 {
                Ok((existing >> 8) << 12)
            } else {
                let saved_cursor = self.vram_cursor;
                let page = self.alloc_vram(bytes, 0x1000).ok_or(status::NO_MEMORY)?;
                if let Err(st) = self.pramin_zero_checked(page, bytes) {
                    self.vram_cursor = saved_cursor;
                    return Err(st);
                }
                // Once the parent PDE write may have stored, retain the child page unless
                // retirement is confirmed (do not roll back `vram_cursor`).
                if let Err((st, may_have_stored)) =
                    self.pramin_write64_checked(entry_addr, ((page >> 12) << 8) | 2)
                {
                    if !may_have_stored {
                        self.vram_cursor = saved_cursor;
                    }
                    return Err(st);
                }
                Ok(page)
            }
        };
        let i3 = (va >> 47) & 0x3;
        let pde2 = read_or_alloc(pde3 + i3 * 8, 0x1000)?;
        let i2 = (va >> 38) & 0x1ff;
        let pde1 = read_or_alloc(pde2 + i2 * 8, 0x1000)?;
        let i1 = (va >> 29) & 0x1ff;
        let pde0 = read_or_alloc(pde1 + i1 * 8, 0x2000)?;
        let i0 = (va >> 21) & 0xff;
        read_or_alloc(pde0 + i0 * 16 + 8, 0x1000)
    }

    #[inline(never)]
    fn rollback_default_map_prefix(
        &mut self,
        va_base: u64,
        written_pages: u64,
        restore_sparse: bool,
    ) {
        if written_pages == 0 {
            return;
        }
        self.last_map_touched_ptes = true;
        if self.unmap_rm_default_vram_checked(va_base, written_pages * 0x1000, restore_sparse)
            != status::OK
        {
            self.last_map_unconfirmed = true;
        }
    }

    /// Maps `page_count` 4 KiB sysmem pages of `os_token` at `va_base` in the RM-managed
    /// default VA space with explicit MMU v2 `read_only` and `volatile` PTE attributes and
    /// invalidates the MMU TLB. Rolls back any partially written PTE prefix on failure
    /// (restoring `SPARSE_PTE` when `restore_sparse` is true) and sets `last_map_unconfirmed`
    /// if rollback invalidation cannot be confirmed.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    /// Maxwell default-space single-page map into the UVM tree PD (the PD channels
    /// actually walk). VOL=0 always: a VOL=1 sysmem PTE reads as non-resident to the
    /// GPU MMU and faults (the Dec-21 GPFIFO stall). Mirrors `uvm_map_range`'s
    /// Maxwell loop minus its `volatile = !is_video`.
    fn map_default_v1_page(
        &mut self,
        pdb: u64,
        va: u64,
        phys: u64,
        is_video: bool,
        read_only: bool,
        kind: u8,
    ) -> bool {
        let walk = match mmu_v1::walk_va(va, 16) {
            Ok(w) => w,
            Err(_) => return false,
        };
        let pde_addr = pdb + u64::from(walk.pde_index) * 8;
        let raw_pde = u64::from(self.pramin_read32(pde_addr))
            | (u64::from(self.pramin_read32(pde_addr + 4)) << 32);
        let dec = mmu_v1::decode_pde_multi(raw_pde);
        let pt_small = if dec.aperture_small == mmu_v1::PdeAperture::VideoMemory
            && dec.addr_small != 0
        {
            dec.addr_small
        } else {
            let Some(pt) = self.alloc_vram(0x2_0000, 0x1000) else {
                return false;
            };
            self.pramin_zero(pt, 0x2_0000);
            let mut next = dec;
            next.aperture_small = mmu_v1::PdeAperture::VideoMemory;
            next.addr_small = pt;
            next.vol_small = false;
            self.pramin_write64(pde_addr, mmu_v1::encode_pde_multi(next));
            pt
        };
        let pte = mmu_v1::encode_pte(mmu_v1::PteParams {
            valid: true,
            privilege: false,
            read_only,
            encrypted: false,
            phys_addr: phys,
            peer_id: 0,
            volatile: false,
            aperture: if is_video {
                mmu_v1::PteAperture::VideoMemory
            } else {
                mmu_v1::PteAperture::SysMemCoh
            },
            lock: false,
            kind,
            comptagline: 0,
            read_disable: false,
            write_disable: false,
        });
        self.pramin_write64(pt_small + u64::from(walk.small_pte_index) * 8, pte);
        true
    }

    pub fn map_rm_default_sysmem_with_flags(
        &mut self,
        va_base: u64,
        os_token: u64,
        start_page: u64,
        page_count: u64,
        read_only: bool,
        volatile: bool,
        restore_sparse: bool,
    ) -> Result<(), NvStatus> {
        let gpu_id = self.gpu_id;
        // Bring-up probe: entry conditions for the Maxwell tree-PD branch below.
        self.note(0x4d58_0b42, u32::from(self.arch_mode.is_maxwell()));
        self.note(
            0x4d58_0b43,
            (unsafe { crate::uvm_node::legacy_tree_root(gpu_id) } >> 12) as u32,
        );
        // Maxwell: the channel PD is the UVM tree PD (v1 format); the v2
        // rm-default PD below is invisible to channels. Map there instead.
        if self.arch_mode.is_maxwell() {
            let pdb = unsafe { crate::uvm_node::legacy_tree_root(gpu_id) };
            if pdb != 0 {
                self.note(0x4d58_0b40, (pdb >> 12) as u32);
                for page in 0..page_count {
                    let mut phys = 0u64;
                    if unsafe {
                        nv_rs_rmapi_os_page_dma(gpu_id, os_token, start_page + page, &mut phys)
                    } != 0
                    {
                        return Err(status::NO_MEMORY);
                    }
                    if !self.map_default_v1_page(
                        pdb,
                        va_base + page * 0x1000,
                        phys,
                        false,
                        read_only,
                        0,
                    ) {
                        return Err(status::NO_MEMORY);
                    }
                }
                self.flush_bus();
                let _ = self.flush_tlb(pdb);
                return Ok(());
            }
        }
        self.map_rm_default_ptes(
            va_base,
            page_count,
            restore_sparse,
            |_| true,
            |page| {
                let mut phys = 0u64;
                if unsafe {
                    nv_rs_rmapi_os_page_dma(gpu_id, os_token, start_page + page, &mut phys)
                } != 0
                {
                    return None;
                }
                // Bring-up diagnostic: dma handle in the e820 hole window or above
                // 4 GiB (rm-default sysmem site; first 8 hits).
                if phys >= 0xe000_0000 {
                    use core::sync::atomic::{AtomicU32, Ordering};
                    static SEEN: AtomicU32 = AtomicU32::new(0);
                    if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
                        unsafe {
                            crate::rmapi_node::gpu_note(gpu_id, 0x4d58_0f20, phys as u32);
                            crate::rmapi_node::gpu_note(gpu_id, 0x4d58_0f21, (phys >> 32) as u32);
                            crate::rmapi_node::gpu_note(
                                gpu_id,
                                0x4d58_0f22,
                                (start_page + page) as u32,
                            );
                        }
                    }
                }
                Some(default_space_sysmem_pte(phys, read_only, volatile))
            },
        )
    }

    /// Maps `page_count` 4 KiB sysmem pages of `os_token` at `va_base` in the RM-managed
    /// default VA space and invalidates the MMU TLB.
    #[inline(never)]
    pub fn map_rm_default_sysmem(
        &mut self,
        va_base: u64,
        os_token: u64,
        start_page: u64,
        page_count: u64,
    ) -> Option<()> {
        self.map_rm_default_sysmem_with_flags(
            va_base, os_token, start_page, page_count, false, true, false,
        )
        .ok()
    }

    /// Read-only walk of the 5-level GV100 MMU v2 page table from `pde3` to the 4 KiB PTE table
    /// covering `va`, returning `Ok(None)` if any intermediate table is absent and propagating
    /// PCI/PRAMIN read errors.
    #[inline(never)]
    fn walk_v2_pte4k_checked(&mut self, pde3: u64, va: u64) -> Result<Option<u64>, NvStatus> {
        let read_next = |entry_addr: u64| -> Result<Option<u64>, NvStatus> {
            let existing = self.pramin_read64_checked(entry_addr)?;
            if existing == u64::MAX {
                return Err(status::INVALID_STATE);
            }
            if (existing & 0x3) == 2 {
                Ok(Some((existing >> 8) << 12))
            } else {
                Ok(None)
            }
        };
        let i3 = (va >> 47) & 0x3;
        let Some(pde2) = read_next(pde3 + i3 * 8)? else {
            return Ok(None);
        };
        let i2 = (va >> 38) & 0x1ff;
        let Some(pde1) = read_next(pde2 + i2 * 8)? else {
            return Ok(None);
        };
        let i1 = (va >> 29) & 0x1ff;
        let Some(pde0) = read_next(pde1 + i1 * 8)? else {
            return Ok(None);
        };
        let i0 = (va >> 21) & 0xff;
        read_next(pde0 + i0 * 16 + 8)
    }

    /// Clears 4 KiB PTEs covering `[va_base, va_base + size)` in the RM-managed default VA space
    /// (or restores `SPARSE_PTE` when `restore_sparse` is true) and invalidates the MMU TLB,
    /// returning `status::OK` only when every page-table walk/write, bus flush, and TLB
    /// invalidation completes without error.
    #[inline(never)]
    pub fn unmap_rm_default_vram_checked(
        &mut self,
        va_base: u64,
        size: u64,
        restore_sparse: bool,
    ) -> NvStatus {
        if size == 0 {
            return status::OK;
        }
        if !self.active || self.pci.is_null() {
            return status::INVALID_STATE;
        }
        // Maxwell: default-space maps live in the UVM tree PD (see
        // map_rm_default_sysmem_with_flags); clear them there.
        if self.arch_mode.is_maxwell() {
            let pdb = unsafe { crate::uvm_node::legacy_tree_root(self.gpu_id) };
            if pdb != 0 {
                let pages = size.div_ceil(0x1000);
                for page in 0..pages {
                    let va = va_base + page * 0x1000;
                    let Ok(walk) = mmu_v1::walk_va(va, 16) else {
                        continue;
                    };
                    let pde_addr = pdb + u64::from(walk.pde_index) * 8;
                    let raw_pde = u64::from(self.pramin_read32(pde_addr))
                        | (u64::from(self.pramin_read32(pde_addr + 4)) << 32);
                    let dec = mmu_v1::decode_pde_multi(raw_pde);
                    if dec.addr_small != 0 {
                        self.pramin_write64(
                            dec.addr_small + u64::from(walk.small_pte_index) * 8,
                            0,
                        );
                    }
                }
                self.flush_bus();
                let _ = self.flush_tlb(pdb);
                return status::OK;
            }
        }
        if self.rm_default_pdb == 0 {
            return status::OK;
        }
        let pde3 = self.rm_default_pdb;
        let fill_pte = if restore_sparse {
            nv_rs_core::mmu::bar2_setup::SPARSE_PTE
        } else {
            0
        };
        let page_count = size.div_ceil(0x1000);
        let Some(span) = page_count.checked_mul(0x1000) else {
            return status::INVALID_ARGUMENT;
        };
        if va_base.checked_add(span - 1).is_none() {
            return status::INVALID_ARGUMENT;
        }
        let mut idx = 0u64;
        while idx < page_count {
            let va = va_base + idx * 0x1000;
            let pte_start = (va >> 12) & 0x1ff;
            let chunk = (512 - pte_start).min(page_count - idx);
            let pte4k = match self.walk_v2_pte4k_checked(pde3, va) {
                Ok(p) => p,
                Err(st) => {
                    let _ = self.flush_bus_checked();
                    let _ = self.flush_tlb_checked(pde3);
                    return st;
                }
            };
            if let Some(pte4k) = pte4k {
                for i in 0..chunk {
                    if let Err((st, _)) =
                        self.pramin_write64_checked(pte4k + (pte_start + i) * 8, fill_pte)
                    {
                        let _ = self.flush_bus_checked();
                        let _ = self.flush_tlb_checked(pde3);
                        return st;
                    }
                }
            }
            idx += chunk;
        }
        if let Err(st) = self.flush_bus_checked() {
            return st;
        }
        match self.flush_tlb_checked(pde3) {
            Ok(()) => status::OK,
            Err(st) => st,
        }
    }

    /// Clears 4 KiB PTEs covering `[va_base, va_base + size)` in the RM-managed default VA space
    /// and invalidates the MMU TLB (used to roll back partial scatter DMA mappings on error).
    #[inline(never)]
    pub fn unmap_rm_default_vram(&mut self, va_base: u64, size: u64) {
        let _ = self.unmap_rm_default_vram_checked(va_base, size, false);
    }

    /// Maps a contiguous VRAM range `[vram_phys, vram_phys + size)` at `va_base` in the
    /// RM-managed default VA space with explicit MMU v2 `pte_kind`, `read_only`, and `volatile`
    /// attributes and invalidates the MMU TLB. Rolls back any partially written PTEs on error
    /// (restoring `SPARSE_PTE` when `restore_sparse` is true) and sets `last_map_unconfirmed`
    /// if rollback cannot be confirmed.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub fn map_rm_default_vram_with_flags(
        &mut self,
        va_base: u64,
        vram_phys: u64,
        size: u64,
        pte_kind: u8,
        read_only: bool,
        volatile: bool,
        restore_sparse: bool,
    ) -> Result<(), NvStatus> {
        if self.arch_mode.is_maxwell() {
            let pdb = unsafe { crate::uvm_node::legacy_tree_root(self.gpu_id) };
            if pdb != 0 {
                self.note(0x4d58_0b41, (pdb >> 12) as u32);
                let pages = size.div_ceil(0x1000);
                for page in 0..pages {
                    if !self.map_default_v1_page(
                        pdb,
                        va_base + page * 0x1000,
                        vram_phys + page * 0x1000,
                        true,
                        read_only,
                        pte_kind,
                    ) {
                        return Err(status::NO_MEMORY);
                    }
                }
                self.flush_bus();
                let _ = self.flush_tlb(pdb);
                return Ok(());
            }
        }
        self.map_rm_default_ptes(
            va_base,
            size.div_ceil(0x1000),
            restore_sparse,
            |span| vram_phys.checked_add(span - 1).is_some(),
            |page| {
                Some(default_space_vram_pte(
                    vram_phys + page * 0x1000,
                    pte_kind,
                    read_only,
                    volatile,
                ))
            },
        )
    }

    /// The PTE loop of [`Self::map_rm_default_sysmem_with_flags`] and [`Self::map_rm_default_vram_with_flags`]:
    /// after the range checks (`va_base` and `phys_span_ok(span)`, both `NV_ERR_NO_MEMORY`), writes `pte(page)` for
    /// each of the `page_count` pages (`None`: `NV_ERR_NO_MEMORY`), then flushes the bus and invalidates the TLB.
    /// Any failure rolls back the PTEs written so far (restoring `SPARSE_PTE` when `restore_sparse`).
    fn map_rm_default_ptes(
        &mut self,
        va_base: u64,
        page_count: u64,
        restore_sparse: bool,
        phys_span_ok: impl FnOnce(u64) -> bool,
        mut pte: impl FnMut(u64) -> Option<u64>,
    ) -> Result<(), NvStatus> {
        self.last_map_unconfirmed = false;
        self.last_map_touched_ptes = false;
        let pde3 = self.ensure_rm_default_pdb().ok_or(status::NO_MEMORY)?;
        if page_count == 0 {
            return Ok(());
        }
        // `va_base` comes from the caller's dmaOffset: refuse a range that wraps the
        // address space before any PTE is written, instead of an overflow trap.
        let span = page_count.checked_mul(0x1000).ok_or(status::NO_MEMORY)?;
        va_base.checked_add(span - 1).ok_or(status::NO_MEMORY)?;
        if !phys_span_ok(span) {
            return Err(status::NO_MEMORY);
        }
        let mut idx = 0u64;
        let mut written = 0u64;
        while idx < page_count {
            let va = va_base + idx * 0x1000;
            let pte4k = match self.walk_or_alloc_v2_pte4k_checked(pde3, va) {
                Ok(p) => p,
                Err(st) => {
                    self.rollback_default_map_prefix(va_base, written, restore_sparse);
                    return Err(st);
                }
            };
            let pte_start = (va >> 12) & 0x1ff;
            let chunk = (512 - pte_start).min(page_count - idx);
            for i in 0..chunk {
                let Some(value) = pte(idx + i) else {
                    self.rollback_default_map_prefix(va_base, written, restore_sparse);
                    return Err(status::NO_MEMORY);
                };
                if let Err((st, may_have_stored)) =
                    self.pramin_write64_checked(pte4k + (pte_start + i) * 8, value)
                {
                    // Only include the current page in rollback if either 32-bit half may have
                    // been stored; a failure before any store preserves an existing exact remap.
                    let rollback_pages = written + u64::from(may_have_stored);
                    self.rollback_default_map_prefix(va_base, rollback_pages, restore_sparse);
                    return Err(st);
                }
                written += 1;
            }
            idx += chunk;
        }
        if let Err(st) = self.flush_bus_checked() {
            self.rollback_default_map_prefix(va_base, written, restore_sparse);
            return Err(st);
        }
        if let Err(st) = self.flush_tlb_checked(pde3) {
            self.rollback_default_map_prefix(va_base, written, restore_sparse);
            return Err(st);
        }
        Ok(())
    }

    /// Maps a contiguous VRAM range `[vram_phys, vram_phys + size)` at `va_base` in the
    /// RM-managed default VA space and invalidates the MMU TLB. Rolls back any partially written
    /// PTEs if intermediate page-table allocation fails midway.
    #[inline(never)]
    pub fn map_rm_default_vram(
        &mut self,
        va_base: u64,
        vram_phys: u64,
        size: u64,
        pte_kind: u8,
    ) -> Option<()> {
        self.map_rm_default_vram_with_flags(va_base, vram_phys, size, pte_kind, false, false, false)
            .ok()
    }

    /// Allocates and programs a live GV100 CE GPFIFO channel instance block + CCSR bind/enable.
    #[inline(never)]
    pub fn uvm_bind_ce_channel(
        &mut self,
        hw_chid: u32,
        pde3: u64,
        gpfifo_va: u64,
        gpfifo_entries: u32,
        userd_phys: u64,
    ) -> Option<u64> {
        if !self.active || self.pci.is_null() || pde3 == 0 || !gpfifo_entries.is_power_of_two() {
            return None;
        }
        let inst = self.alloc_vram(0x1000, 0x1000)?;
        let mb = self.alloc_vram(0x1000, 0x1000)?;
        self.pramin_zero(inst, 0x1000);
        self.pramin_zero(mb, 0x1000);

        let pdb_lo = ((pde3 as u32) & !0xfff) | 0xc00;
        let pdb_hi = (pde3 >> 32) as u32;
        self.pramin_write32(inst + 0x200, pdb_lo);
        self.pramin_write32(inst + 0x204, pdb_hi);
        self.pramin_write32(inst + 0x208, 0xffff_ffff);
        self.pramin_write32(inst + 0x20c, 0x0001_ffff);

        // Subcontext 0 valid with PDB.
        self.pramin_write32(inst + 0x298, 0x1);
        self.pramin_write32(inst + 0x29c, 0x0);
        self.pramin_write32(inst + 0x2a0, pdb_lo);
        self.pramin_write32(inst + 0x2a4, pdb_hi);
        for sc in 1..64u64 {
            let off = 0x2a0 + sc * 16;
            self.pramin_write32(inst + off, 1);
            self.pramin_write32(inst + off + 4, 1);
        }

        // RAMFC words matching `fifo::initialize_ramfc` + `fifo::userd_words` bit-for-bit.
        let userd_lo = (userd_phys as u32) | 2; // Aperture::SystemCoherent = 2
        let userd_hi = ((userd_phys >> 32) as u32) & 0xff;
        self.pramin_write32(inst + 0x08, userd_lo);
        self.pramin_write32(inst + 0x0c, userd_hi);
        self.pramin_write32(inst + 0x10, 0xface);
        self.pramin_write32(inst + 0x30, 0x7fff_f902);
        self.pramin_write32(inst + 0x48, gpfifo_va as u32);
        self.pramin_write32(
            inst + 0x4c,
            (((gpfifo_va >> 32) as u32) & 0xff) | (gpfifo_entries.trailing_zeros() << 16),
        );
        self.pramin_write32(inst + 0x84, 0x2040_0000);
        self.pramin_write32(inst + 0x94, 0x3000_0001);
        self.pramin_write32(inst + 0xac, 0x0002_0000);
        // UVM channels are privileged (CE physical vidmem writes + MEM_OP TLB invalidates):
        // RAMFC 0xe4 = 0x20 (HCE_CTRL_PRIV) and 0xf4 = 0x1120 (bit 8 = flag_3f9 / PRIV).
        self.pramin_write32(inst + 0xe4, 0x20);
        self.pramin_write32(inst + 0xe8, hw_chid);
        self.pramin_write32(inst + 0xf4, 0x1120);
        self.pramin_write32(inst + 0xf8, 0x1000_3080);
        self.pramin_write32(inst + 0xfc, 0);
        self.pramin_write32(inst + 0x218, 0);
        self.pramin_write32(inst + 0x220, mb as u32);
        self.pramin_write32(inst + 0x224, (mb >> 32) as u32);
        self.flush_bus();

        let bind_word = nv_rs_core::fifo::ccsr_binding(inst, Aperture::Video).ok()?;
        let gpu_id = self.gpu_id;
        let _ = self.bind(gpu_id, hw_chid, bind_word);
        let _ = self.enable(gpu_id, hw_chid);
        Some(inst)
    }

    /// Submits a GV100 CE runlist containing all active UVM channels on `runlist`,
    /// and caches them so subsequent RM user runlist rebuilds preserve them.
    #[inline(never)]
    pub fn uvm_submit_ce_runlist(
        &mut self,
        runlist: u32,
        entries: &[(u16, u16, u64, u64)],
    ) -> NvStatus {
        if !self.active || self.pci.is_null() {
            return status::INVALID_STATE;
        }
        if (runlist as usize) >= MAX_RUNLISTS {
            return status::INVALID_ARGUMENT;
        }
        let rl = runlist as usize;
        let mut next = KernelVec::new();
        for &src in entries.iter() {
            if next.push(src).is_none() {
                next.clear_and_free();
                return status::NO_MEMORY;
            }
        }
        let mut prev = core::mem::replace(&mut self.uvm_rl_entries[rl], next);
        let gpu_id = self.gpu_id;
        let st = self.runlist_begin(gpu_id, runlist);
        if st != status::OK {
            let mut failed = core::mem::replace(&mut self.uvm_rl_entries[rl], prev);
            failed.clear_and_free();
            return st;
        }
        let st = self.runlist_submit(gpu_id, runlist);
        if st != status::OK {
            let mut failed = core::mem::replace(&mut self.uvm_rl_entries[rl], prev);
            failed.clear_and_free();
            return st;
        }
        prev.clear_and_free();
        status::OK
    }

    /// Phase 1 of `_nv028267rm` UVM CE channel teardown: disable channel, preempt TSG, bus flush.
    #[inline(never)]
    pub fn uvm_disable_preempt_ce_channel(&mut self, hw_tsg_id: u32, hw_chid: u32) -> NvStatus {
        if !self.active || self.pci.is_null() {
            return status::INVALID_STATE;
        }
        let gpu_id = self.gpu_id;
        let st = self.disable(gpu_id, hw_chid);
        if st != status::OK {
            return st;
        }
        let st = self.preempt_group(gpu_id, hw_tsg_id, true, None);
        self.flush_bus();
        st
    }

    /// Phase 2 of `_nv028267rm` UVM CE channel teardown (after runlist removal): flush runlist,
    /// snapshot channel status, unbind CCSR, and flush bus.
    #[inline(never)]
    pub fn uvm_finish_unbind_ce_channel(&mut self, hw_chid: u32) -> NvStatus {
        if !self.active || self.pci.is_null() {
            return status::INVALID_STATE;
        }
        let gpu_id = self.gpu_id;
        self.runlist_flush(gpu_id);
        let ch_st = self.channel_status(gpu_id, hw_chid);
        if ch_st == u32::MAX {
            return status::RESOURCE_LOST;
        }
        let st = self.unbind(gpu_id, hw_chid);
        self.flush_bus();
        st
    }

    /// Migrates a UVM VA space's top-level PDE3 to UVM's externally allocated page directory
    /// (`nvUvmInterfaceSetPageDirectory`): copies RM's `old_pde3[0]` (`0..128 TB`) into
    /// `new_pde3[0]`, updates the PDB + subcontext 0 in every channel instance block, and
    /// invalidates the GV100 MMU TLB.
    #[inline(never)]
    pub fn uvm_set_page_directory(
        &mut self,
        old_pde3: u64,
        new_pde3: u64,
        vidmem: bool,
        channel_insts: &[u64],
    ) {
        if !self.active || self.pci.is_null() || old_pde3 == 0 || new_pde3 == 0 {
            return;
        }
        // Maxwell (pr1623): skip the PDE3 slot-0 copy (the v2-format entry would
        // land in slot 0 of the v1 tree PD), encode the v1 PDB word (no VER2 bit;
        // per-VAS 64K bit11 on GM20x), and skip the subcontext +0x2a0 writes.
        let maxwell = self.arch_mode.is_maxwell();
        if vidmem && !maxwell {
            let rm_pde3_0_lo = self.pramin_read32(old_pde3);
            let rm_pde3_0_hi = self.pramin_read32(old_pde3 + 4);
            self.pramin_write32(new_pde3, rm_pde3_0_lo);
            self.pramin_write32(new_pde3 + 4, rm_pde3_0_hi);
        }
        let pdb_lo = if maxwell {
            let mut lo = (new_pde3 as u32) & !0xfff;
            if matches!(
                self.arch_mode,
                EngineArchMode::Maxwell(ChipId::Gm200 | ChipId::Gm204 | ChipId::Gm206)
            ) {
                lo |= 0x800;
            }
            if !vidmem {
                lo |= 0x6;
            }
            lo
        } else {
            let aperture_bits: u32 = if vidmem { 0x0 } else { 0x2 };
            ((new_pde3 as u32) & !0xfff) | 0xc00 | aperture_bits
        };
        let pdb_hi = (new_pde3 >> 32) as u32;
        for &inst in channel_insts {
            if inst != 0 {
                self.pramin_write32(inst + 0x200, pdb_lo);
                self.pramin_write32(inst + 0x204, pdb_hi);
                if !maxwell {
                    self.pramin_write32(inst + 0x2a0, pdb_lo);
                    self.pramin_write32(inst + 0x2a4, pdb_hi);
                }
            }
        }
        self.flush_bus();
        let _ = self.flush_tlb(old_pde3);
        if vidmem {
            let _ = self.flush_tlb(new_pde3);
        }
    }

    /// Maps the 3 global GR circular buffers (`BUNDLE_CB`, `PAGEPOOL`, `ATTRIBUTE_CB`)
    /// referenced by the saved golden context image into a stock-UVM-owned VRAM V2 page
    /// directory (`pde3`), walking existing PDEs via PRAMIN without clobbering any
    /// UVM-created entries, then flushes the bus and invalidates the GV100 MMU TLB.
    #[inline(never)]
    pub fn uvm_map_global_ctx_in_pde3(&mut self, pde3: u64) {
        use nv_rs_core::uvm::mmu_v2;
        use nv_rs_core::uvm::va_space::Protection;

        if !self.active || self.pci.is_null() || pde3 == 0 {
            return;
        }
        let globals = self.global_ctx_buffers_phys();
        for &(va_base, phys_base, size) in &globals {
            if va_base == 0 || phys_base == 0 || size == 0 {
                continue;
            }
            let pages = size / mmu_v2::PAGE_4K;
            for p in 0..pages {
                let va = va_base + p * mmu_v2::PAGE_4K;
                let phys = phys_base + p * mmu_v2::PAGE_4K;
                let (i3, i2, i1, i0, ip) = mmu_v2::va_indices_4k(va);

                let e3_addr = pde3 + u64::from(i3) * 8;
                let e3 = u64::from(self.pramin_read32(e3_addr))
                    | (u64::from(self.pramin_read32(e3_addr + 4)) << 32);
                let pde2 = if (e3 & 0x6) == 0 {
                    let Some(pg) = self.alloc_vram(0x1000, 0x1000) else {
                        return;
                    };
                    self.pramin_zero(pg, 0x1000);
                    self.pramin_write64(e3_addr, mmu_v2::make_single_pde(pg, true));
                    pg
                } else {
                    ((e3 >> 8) & 0x01ff_ffff) << 12
                };

                let e2_addr = pde2 + u64::from(i2) * 8;
                let e2 = u64::from(self.pramin_read32(e2_addr))
                    | (u64::from(self.pramin_read32(e2_addr + 4)) << 32);
                let pde1 = if (e2 & 0x6) == 0 {
                    let Some(pg) = self.alloc_vram(0x1000, 0x1000) else {
                        return;
                    };
                    self.pramin_zero(pg, 0x1000);
                    self.pramin_write64(e2_addr, mmu_v2::make_single_pde(pg, true));
                    pg
                } else {
                    ((e2 >> 8) & 0x01ff_ffff) << 12
                };

                let e1_addr = pde1 + u64::from(i1) * 8;
                let e1 = u64::from(self.pramin_read32(e1_addr))
                    | (u64::from(self.pramin_read32(e1_addr + 4)) << 32);
                let pde0 = if (e1 & 0x6) == 0 {
                    let Some(pg) = self.alloc_vram(0x1000, 0x1000) else {
                        return;
                    };
                    self.pramin_zero(pg, 0x1000);
                    self.pramin_write64(e1_addr, mmu_v2::make_single_pde(pg, true));
                    pg
                } else {
                    ((e1 >> 8) & 0x01ff_ffff) << 12
                };

                let e0_small_addr = pde0 + u64::from(i0) * 16 + 8;
                let e0 = u64::from(self.pramin_read32(e0_small_addr))
                    | (u64::from(self.pramin_read32(e0_small_addr + 4)) << 32);
                let pt = if (e0 & 0x6) == 0 {
                    let Some(pg) = self.alloc_vram(0x1000, 0x1000) else {
                        return;
                    };
                    self.pramin_zero(pg, 0x1000);
                    self.pramin_write64(e0_small_addr, mmu_v2::make_dual_pde_small(pg, true));
                    pg
                } else {
                    ((e0 >> 8) & 0x01ff_ffff) << 12
                };

                let pte = mmu_v2::make_pte_4k(phys, true, Protection::ReadWriteAtomic, true);
                self.pramin_write64(pt + u64::from(ip) * 8, pte);
            }
        }
        self.flush_bus();
        let _ = self.flush_tlb(pde3);
    }

    /// Builds a real 5-level GV100 V2 page directory in VRAM mapping `ctx_vram`
    /// and the global GR circular buffers (`BUNDLE_CB`, `PAGEPOOL`, `ATTRIBUTE_CB`),
    /// commits the PDB + subcontext table + `NV_RAMIN_ENGINE_WFI_PTR` (`MODE_VIRTUAL = 4`)
    /// + `RAMFC + 0xac = 0x3_0000` into `scratch_inst`, and invalidates the MMU TLB.
    fn setup_golden_instance_block(
        &mut self,
        scratch_inst: u64,
        ctx_vram: u64,
        ctx_size: u64,
    ) -> Option<nv_rs_core::gpu::gr_golden::GlobalCtxBuffers> {
        let pde3 = self.alloc_vram(0x1000, 0x1000)?;
        let pde2 = self.alloc_vram(0x1000, 0x1000)?;
        let pde1 = self.alloc_vram(0x1000, 0x1000)?;
        let pde0 = self.alloc_vram(0x2000, 0x1000)?;
        self.pramin_zero(pde3, 0x1000);
        self.pramin_zero(pde2, 0x1000);
        self.pramin_zero(pde1, 0x1000);
        self.pramin_zero(pde0, 0x2000);

        let pde3_idx = (GOLDEN_CTX_VA >> 47) & 0x3;
        let pde2_idx = (GOLDEN_CTX_VA >> 38) & 0x1ff;
        let pde1_idx = (GOLDEN_CTX_VA >> 29) & 0x1ff;

        // V2 PDE entry in VID_MEM: ((child_phys >> 12) << 8) | 2 (matches bar1_setup.rs).
        self.pramin_write64(pde3 + pde3_idx * 8, ((pde2 >> 12) << 8) | 2);
        self.pramin_write64(pde2 + pde2_idx * 8, ((pde1 >> 12) << 8) | 2);
        self.pramin_write64(pde1 + pde1_idx * 8, ((pde0 >> 12) << 8) | 2);

        // Allocate VRAM for BUNDLE_CB (12 KiB), PAGEPOOL (128 KiB), ATTRIBUTE_CB (~9.5 MiB).
        let bundle_phys = self.alloc_vram(u64::from(GOLDEN_BUNDLE_CB_SIZE), 0x1000)?;
        self.pramin_zero(bundle_phys, u64::from(GOLDEN_BUNDLE_CB_SIZE));
        let pagepool_phys = self.alloc_vram(GOLDEN_PAGEPOOL_SIZE, 0x1000)?;
        self.pramin_zero(pagepool_phys, GOLDEN_PAGEPOOL_SIZE);
        let attrib_bytes = u64::from(GOLDEN_ATTRIB_CB_SIZE).div_ceil(0x1000) * 0x1000;
        let attrib_phys = self.alloc_vram(attrib_bytes, 0x1000)?;
        self.bundle_cb_phys = bundle_phys;
        self.pagepool_phys = pagepool_phys;
        self.attrib_cb_phys = attrib_phys;

        self.map_v2_range_in_pde0(pde0, GOLDEN_CTX_VA, ctx_vram, ctx_size)?;
        self.map_v2_range_in_pde0(
            pde0,
            GOLDEN_BUNDLE_CB_VA,
            bundle_phys,
            u64::from(GOLDEN_BUNDLE_CB_SIZE),
        )?;
        self.map_v2_range_in_pde0(
            pde0,
            GOLDEN_PAGEPOOL_VA,
            pagepool_phys,
            GOLDEN_PAGEPOOL_SIZE,
        )?;
        self.map_v2_range_in_pde0(pde0, GOLDEN_ATTRIB_CB_VA, attrib_phys, attrib_bytes)?;

        // Instance block (`_nv040832rm` + `_nv019334rm` / `_nv027693rm`).
        let pdb_lo = ((pde3 as u32) & !0xfff) | 0xc00;
        let pdb_hi = (pde3 >> 32) as u32;
        self.pramin_write32(scratch_inst + 0x200, pdb_lo);
        self.pramin_write32(scratch_inst + 0x204, pdb_hi);
        self.pramin_write32(scratch_inst + 0x208, 0xffff_ffff);
        self.pramin_write32(scratch_inst + 0x20c, 0x0001_ffff);

        let wfi_lo = ((GOLDEN_CTX_VA as u32) & !0xfff) | 0x4;
        let wfi_hi = ((GOLDEN_CTX_VA >> 32) as u32) & 0xff;
        self.pramin_write32(scratch_inst + 0x210, wfi_lo);
        self.pramin_write32(scratch_inst + 0x214, wfi_hi);

        self.pramin_write32(scratch_inst + 0x298, 0x3);
        self.pramin_write32(scratch_inst + 0x29c, 0);
        for sc in 0..64u64 {
            let off = 0x2a0 + sc * 16;
            if sc < 2 {
                self.pramin_write32(scratch_inst + off, pdb_lo);
                self.pramin_write32(scratch_inst + off + 4, pdb_hi);
            } else {
                self.pramin_write32(scratch_inst + off, 1);
                self.pramin_write32(scratch_inst + off + 4, 1);
            }
        }
        self.pramin_write32(scratch_inst + 0xac, 0x3_0000);
        self.flush_bus();

        // Invalidate MMU TLB for this PDB (`bar1_setup.rs` INVALIDATE_ENTRIES = 0x8000_00c5).
        self.wr32(MMU_INVALIDATE_PDB_REG, ((pde3 >> 12) as u32) << 4);
        self.wr32(MMU_INVALIDATE_UPPER_REG, 0);
        self.wr32(MMU_INVALIDATE_REG, 0x8000_00c5);
        for _ in 0..10_000 {
            let v = self.rd32(MMU_INVALIDATE_REG);
            if v == u32::MAX || v & 0x8000_0000 == 0 {
                break;
            }
        }
        self.flush_bus();
        Some(nv_rs_core::gpu::gr_golden::GlobalCtxBuffers {
            bundle_cb_va: GOLDEN_BUNDLE_CB_VA,
            bundle_cb_size: GOLDEN_BUNDLE_CB_REG_SIZE,
            pagepool_va: GOLDEN_PAGEPOOL_VA,
            attrib_cb_va: GOLDEN_ATTRIB_CB_VA,
            attrib_cb_size: GOLDEN_ATTRIB_CB_SIZE,
        })
    }

    fn flush_bus_checked(&self) -> Result<(), NvStatus> {
        self.pci_write32_checked(BUS_FLUSH_REG, 1)?;
        for _ in 0..10_000 {
            let v = self.pci_read32_checked(BUS_FLUSH_REG)?;
            if v == u32::MAX {
                return Err(status::INVALID_STATE);
            }
            if v & 1 == 0 {
                return Ok(());
            }
        }
        Err(status::TIMEOUT)
    }

    fn flush_bus(&self) {
        let _ = self.flush_bus_checked();
    }

    /// W1C-clears any pending PBDMA (`0x40108`/`0x40148`), PFIFO (`0x2100`), and HUB
    /// MMU fault (`0x100e60`/`0x259c`) interrupt bits so subsequent runlists and unload
    /// see a clean PFIFO state.
    #[inline(never)]
    fn clear_pfifo_pbdma_intrs(&self) {
        if self.pci.is_null() {
            return;
        }
        for p in 0..14u64 {
            // Stop at the end of the PFIFO window, not only on a failed read. A PBDMA
            // block this chip does not implement answers with a PRI fault word
            // (`0xbad00100` from `0x4_46000` on GM204, measured 2026-12-16), which is not
            // `u32::MAX`, so the old test fell through and W1C'd the fault word back into
            // an undecoded address on every call.
            let i0 = self.rd32(0x4_0108 + p * 0x2000);
            if i0 == u32::MAX {
                return;
            }
            if is_pri_fault_word(i0) {
                // Past the last PBDMA: stop the walk but still clear the global PFIFO and
                // MMU fault words below, which this loop used to reach on GM204.
                break;
            }
            if i0 != 0 {
                self.wr32(0x4_0108 + p * 0x2000, i0);
            }
            let i1 = self.rd32(0x4_0148 + p * 0x2000);
            if i1 == u32::MAX {
                return;
            }
            if is_pri_fault_word(i1) {
                break;
            }
            if i1 != 0 {
                self.wr32(0x4_0148 + p * 0x2000, i1);
            }
        }
        let intr = self.rd32(0x2100);
        if intr == u32::MAX {
            return;
        }
        if intr != 0 {
            self.wr32(0x2100, intr);
        }
        let fstat = self.rd32(0x10_0e60);
        if fstat != 0 && fstat != u32::MAX {
            self.wr32(0x10_0e60, 0x8000_0000);
        }
        let fid = self.rd32(0x259c);
        if fid != 0 && fid != u32::MAX {
            self.wr32(0x259c, fid);
        }
        self.flush_bus();
    }

    /// Activates the live engine for `gpu_id` with a live PCI lease, FECS context sizes,
    /// and netlist golden-context regions. Populates `gr_ctx_vram` with a FECS-saved
    /// golden GR context image before exposing the GPU to userspace.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub fn activate(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        main_ctx_size: u64,
        bar1_base: u64,
        bar1_bytes: u64,
        vram_usable: u64,
        golden: &nv_rs_core::gpu::gr_golden::GoldenRegions<'_>,
        runlists: &dyn RunlistOwner,
    ) {
        self.gpu_id = gpu_id;
        self.pci = pci;
        self.arch_mode = EngineArchMode::VoltaGv100;
        let mut hw_pce_key = 0u64;
        for i in 0..9u64 {
            hw_pce_key |= u64::from(self.rd32(0x10_4040 + i * 4) & 0xf) << (i * 4);
        }
        self.ce_pce2lce_key = hw_pce_key;
        self.reset_mig_and_pmu_defaults(false);
        self.bar1_identity_base = bar1_base;
        self.bar1_identity_bytes = bar1_bytes;
        let (vram_cursor, vram_floor, _) = gv100_vram_window(vram_usable);
        self.vram_cursor = vram_cursor;
        self.vram_floor = vram_floor;
        self.clear_vram_free();
        self.disarm_pgraph_irq();
        self.used_runlists = 0;
        self.tracked_tsgs.clear_and_free();
        self.tracked_channels.clear_and_free();
        for slot in self.p2p_peers.iter_mut() {
            unsafe { core::ptr::write_volatile(slot, P2pPeerSlot::empty()) };
        }
        let num_ch = self.rd32(0x2008);
        self.num_channels = if num_ch != 0 && num_ch != u32::MAX {
            num_ch
        } else {
            0x1000
        };
        if let Some(dummy) = self.alloc_vram(0x1000, 0x1000) {
            self.pramin_zero(dummy, 0x1000);
            self.dummy_page = dummy;
        }
        for rl in 0..MAX_RUNLISTS {
            for b in 0..2 {
                if let Some(addr) = self.alloc_vram(RUNLIST_BYTES, 0x1000) {
                    self.runlist_bufs[rl][b] = addr;
                }
            }
            self.runlist_flip[rl] = 0;
            self.runlist_pending[rl] = [false; 2];
        }
        let main_sz = if main_ctx_size != 0 {
            main_ctx_size
        } else {
            0x18_0000
        };
        self.gr_ctx_sizes[0] = ContextBuffer {
            size: main_sz,
            alignment: 0x1000,
        };
        self.gr_ctx_sizes[1] = ContextBuffer {
            size: 0x1000,
            alignment: 0x1000,
        };
        self.gr_ctx_count = 2;
        let mut golden_ok = false;
        if let Some(ctx_vram) = self.alloc_vram(main_sz, 0x1000) {
            self.pramin_zero(ctx_vram, main_sz);
            // `_nv033210rm`: golden header word at +0x1c = 1 before FECS method 0x09.
            self.pramin_write32(ctx_vram + 0x1c, 1);
            self.gr_ctx_vram = ctx_vram;
            if let Some(scratch_inst) = self.alloc_vram(0x1000, 0x1000) {
                self.pramin_zero(scratch_inst, 0x1000);
                if let Some(global_cbs) =
                    self.setup_golden_instance_block(scratch_inst, ctx_vram, main_sz)
                {
                    GOLDEN_SCRATCH_INST.store(scratch_inst, Ordering::Release);
                    let out = nv_rs_core::gpu::gr_golden::create_golden_diag(
                        self,
                        scratch_inst,
                        golden,
                        &global_cbs,
                    );
                    unsafe {
                        nv_rs_bringup_note(pci, NOTE_GOLDEN, out.status.0);
                        nv_rs_bringup_note(pci, NOTE_GOLDEN_STEP, out.step);
                        nv_rs_bringup_note(pci, NOTE_GOLDEN_MB0, out.fecs_mailbox0);
                        nv_rs_bringup_note(pci, NOTE_GOLDEN_STAT, out.gr_status);
                    }
                    golden_ok = out.status == NvStatus::OK;
                }
            }
            self.flush_bus();
        }
        // Fail-closed: only expose live channel scheduling if golden context creation succeeded.
        self.active = golden_ok;
        if self.active {
            self.arm_pgraph_irq();
            self.enable_replayable_fault_buffer();
            self.init_scrub_ce(runlists);
            self.extend_bar1_identity_map(vram_usable);
        }
    }

    /// Extends GV100 BAR1's 1:1 2 MiB huge-page identity map beyond `bar1_bringup`'s initial
    /// `0..2 GiB - 2 MiB` window (`dir_idx 0..=3`) to cover all usable user VRAM (`video_last + 1`),
    /// clamped to the PCI BAR1 aperture (`bar1_aperture - bar1_identity_base`).
    ///
    /// Without this, any `NV01_MEMORY_LOCAL_USER` (`0x40`) CPU BAR1 mapping — notably a second
    /// process's channel `USERD` allocated above 2 GiB VRAM after a large model is resident —
    /// lands on `SPARSE` PDE1 entries (`dir_idx >= 4`), silently dropping `GP_PUT` writes!
    #[inline(never)]
    fn extend_bar1_identity_map(&mut self, vram_usable: u64) {
        self.bar1_ext_pde1 = 0;
        self.bar1_ext_dir_end = 0;
        self.bar1_ext_bytes = 0;
        if !self.active
            || self.pci.is_null()
            || !matches!(self.arch_mode, EngineArchMode::VoltaGv100)
            || self.bar1_identity_base == 0
        {
            return;
        }
        let mut aperture = 0u64;
        if unsafe { nv_rs_pci_bar1_bytes(self.pci, &mut aperture) } != 0 || aperture <= 0x8000_0000
        {
            return;
        }
        // Read BAR1_BLOCK (0x1704): valid bit 31, Video aperture bits 29:28 == 0, addr >> 12 in 27:0.
        let bar1_blk = self.rd32(0x1704);
        if (bar1_blk & 0x8000_0000) == 0 || (bar1_blk & 0x3000_0000) != 0 {
            return;
        }
        let bar1_inst = u64::from(bar1_blk & 0x0fff_ffff) << 12;
        let pdb_lo = self.pramin_read32(bar1_inst + 0x200);
        let pdb_hi = self.pramin_read32(bar1_inst + 0x204);
        if (pdb_lo & 0x3) != 0 {
            return;
        }
        let pde3 = u64::from(pdb_lo & !0xfff) | (u64::from(pdb_hi & 0xff) << 32);
        if pde3 == 0 {
            return;
        }
        let rd64 = |eng: &Self, addr: u64| -> u64 {
            u64::from(eng.pramin_read32(addr)) | (u64::from(eng.pramin_read32(addr + 4)) << 32)
        };
        let pde3_e0 = rd64(self, pde3);
        if (pde3_e0 & 0x6) != 2 {
            return;
        }
        let pde2 = ((pde3_e0 >> 8) & 0x0fff_ffff) << 12;
        let pde2_e0 = rd64(self, pde2);
        if (pde2_e0 & 0x6) != 2 {
            return;
        }
        let pde1 = ((pde2_e0 >> 8) & 0x0fff_ffff) << 12;
        if pde1 == 0 {
            return;
        }

        let (_, _, video_last) = gv100_vram_window(vram_usable);
        let max_phys = aperture.saturating_sub(self.bar1_identity_base) & !0x1f_ffff;
        let target_phys = video_last
            .saturating_add(1)
            .div_ceil(0x20_0000)
            .saturating_mul(0x20_0000)
            .min(max_phys);
        let start_va: u64 = 0x8000_0000; // dir_idx 4 (first 512 MiB PDE0 past bar1_bringup's 0..2 GiB)
        if target_phys + self.bar1_identity_base <= start_va {
            return;
        }
        let end_va = target_phys + self.bar1_identity_base;
        let mut max_dir = 4u32;
        let mut dir_va = start_va;
        while dir_va < end_va {
            let dir_idx = (dir_va >> 29) as u32;
            if dir_idx >= 512 {
                break;
            }
            let Some(pde0) = self.alloc_vram(0x1000, 0x1000) else {
                break;
            };
            self.pramin_zero(pde0, 0x1000);
            for slot in 0..256u64 {
                let va = dir_va + (slot << 21);
                if va >= end_va {
                    break;
                }
                let phys = va - self.bar1_identity_base;
                // 2 MiB huge-page PTE in PDE0 dual entry (low 8B = PTE, high 8B = 0):
                // VALID=1 | VID_MEM(0) | VOL=0 | RO=0 | ATOMIC_DISABLE=0 | KIND=0.
                let pte_lo = ((phys >> 12) << 8) | 0x01;
                self.pramin_write64(pde0 + slot * 16, pte_lo);
                self.pramin_write64(pde0 + slot * 16 + 8, 0);
            }
            let pde1_val = ((pde0 >> 12) << 8) | 0x02; // bar2_setup::directory_pointer(pde0)
            self.pramin_write64(pde1 + u64::from(dir_idx) * 8, pde1_val);
            max_dir = dir_idx + 1;
            dir_va += 1u64 << 29;
        }
        self.bar1_ext_pde1 = pde1;
        self.bar1_ext_dir_end = max_dir;
        self.bar1_ext_bytes = 0;
        self.flush_bus();
        // Invalidate BAR1 MMU TLB (VID_MEM PDB aperture = 0, INVALIDATE_ENTRIES = 0x8000_00c5).
        let mut ready = false;
        for _ in 0..10_000 {
            let v = self.rd32(0x10_0c80);
            if v == u32::MAX {
                return;
            }
            if v & 0x00ff_0000 != 0 {
                ready = true;
                break;
            }
        }
        if !ready {
            return;
        }
        self.wr32(MMU_INVALIDATE_PDB_REG, ((pde3 >> 12) as u32) << 4);
        self.wr32(MMU_INVALIDATE_UPPER_REG, ((pde3 >> 40) & 0xf_ffff) as u32);
        self.wr32(MMU_INVALIDATE_REG, 0x8000_00c5);
        let mut acked = false;
        for _ in 0..10_000 {
            let v = self.rd32(0x10_0c80);
            if v == u32::MAX {
                return;
            }
            if v & 0x8000 != 0 {
                acked = true;
                break;
            }
        }
        if !acked {
            return;
        }
        self.flush_bus();
        // Publish extended BAR1 extent only after invalidation completes so peer P2P
        // never observes an uninvalidated translation.
        self.bar1_ext_bytes = if max_dir > 4 {
            (u64::from(max_dir) << 29).min(end_va) - self.bar1_identity_base
        } else {
            0
        };
        let mapped_mib = ((u64::from(max_dir) << 29).min(end_va) - self.bar1_identity_base) >> 20;
        unsafe { nv_rs_bringup_note(self.pci, NOTE_BAR1_EXTEND, mapped_mib as u32) };
    }

    /// Restores extended BAR1 PDE1 entries `[4..bar1_ext_dir_end)` back to `SPARSE (8)` before
    /// `bar1_bringup` tears down `bar1_setup::Space`.
    #[inline(never)]
    fn restore_bar1_extended_pde1(&mut self) {
        if self.bar1_ext_pde1 != 0 && self.bar1_ext_dir_end > 4 && !self.pci.is_null() {
            for dir_idx in 4..self.bar1_ext_dir_end {
                self.pramin_write64(self.bar1_ext_pde1 + u64::from(dir_idx) * 8, 8);
            }
            self.flush_bus();
        }
        self.bar1_ext_pde1 = 0;
        self.bar1_ext_dir_end = 0;
        self.bar1_ext_bytes = 0;
    }

    /// Initializes the internal GV100 Copy Engine (`0xC3B5`) channel on CE3 (`SCRUB_RUNLIST = 7`,
    /// reserved top TSG/ChID `0xffe`) with VRAM-resident instance block, page tables, GPFIFO,
    /// pushbuffer, USERD, and completion semaphore. Fail-closed if self-test semaphore times out.
    #[inline(never)]
    fn init_scrub_ce(&mut self, runlists: &dyn RunlistOwner) {
        self.scrub_ce.active = false;
        self.scrub_ce.inst_vram = 0;
        self.scrub_ce.userd_vram = 0;
        self.scrub_ce.gpfifo_vram = 0;
        self.scrub_ce.pb_vram = 0;
        self.scrub_ce.sem_vram = 0;
        self.scrub_ce.gp_put = 0;
        self.scrub_ce.seq = 0;
        if !self.active
            || self.pci.is_null()
            || !matches!(self.arch_mode, EngineArchMode::VoltaGv100)
        {
            return;
        }
        let Some((pde3, pde0)) = self.uvm_create_vas() else {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 1) };
            return;
        };
        // 3 contiguous 4 KiB pages in VRAM: GPFIFO (0x0000), pushbuffer (0x1000), semaphore (0x2000).
        let Some(ring_vram) = self.alloc_vram(0x3000, 0x1000) else {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 2) };
            return;
        };
        let Some(userd_vram) = self.alloc_vram(0x1000, 0x1000) else {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 3) };
            return;
        };
        let Some(inst_vram) = self.alloc_vram(0x1000, 0x1000) else {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 4) };
            return;
        };
        let Some(mb_vram) = self.alloc_vram(0x1000, 0x1000) else {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 5) };
            return;
        };
        self.pramin_zero(ring_vram, 0x3000);
        self.pramin_zero(userd_vram, 0x1000);
        self.pramin_zero(inst_vram, 0x1000);
        self.pramin_zero(mb_vram, 0x1000);

        if self
            .map_v2_range_in_pde0(pde0, SCRUB_GPFIFO_VA, ring_vram, 0x3000)
            .is_none()
        {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 6) };
            return;
        }

        // Program GV100 privileged CE instance block (matching `uvm_bind_ce_channel`,
        // with `Aperture::Video` (0) for USERD and VRAM PDB).
        let pdb_lo = ((pde3 as u32) & !0xfff) | 0xc00;
        let pdb_hi = (pde3 >> 32) as u32;
        self.pramin_write32(inst_vram + 0x200, pdb_lo);
        self.pramin_write32(inst_vram + 0x204, pdb_hi);
        self.pramin_write32(inst_vram + 0x208, 0xffff_ffff);
        self.pramin_write32(inst_vram + 0x20c, 0x0001_ffff);
        self.pramin_write32(inst_vram + 0x298, 0x1);
        self.pramin_write32(inst_vram + 0x29c, 0x0);
        self.pramin_write32(inst_vram + 0x2a0, pdb_lo);
        self.pramin_write32(inst_vram + 0x2a4, pdb_hi);
        for sc in 1..64u64 {
            let off = 0x2a0 + sc * 16;
            self.pramin_write32(inst_vram + off, 1);
            self.pramin_write32(inst_vram + off + 4, 1);
        }
        let userd_lo = userd_vram as u32; // Aperture::Video = 0
        let userd_hi = ((userd_vram >> 32) as u32) & 0xff;
        self.pramin_write32(inst_vram + 0x08, userd_lo);
        self.pramin_write32(inst_vram + 0x0c, userd_hi);
        self.pramin_write32(inst_vram + 0x10, 0xface);
        self.pramin_write32(inst_vram + 0x30, 0x7fff_f902);
        self.pramin_write32(inst_vram + 0x48, SCRUB_GPFIFO_VA as u32);
        self.pramin_write32(
            inst_vram + 0x4c,
            (((SCRUB_GPFIFO_VA >> 32) as u32) & 0xff)
                | (SCRUB_GPFIFO_ENTRIES.trailing_zeros() << 16),
        );
        self.pramin_write32(inst_vram + 0x84, 0x2040_0000);
        self.pramin_write32(inst_vram + 0x94, 0x3000_0001);
        self.pramin_write32(inst_vram + 0xac, 0x0002_0000);
        // Privileged CE channel: HCE_CTRL_PRIV (0xe4 = 0x20) + PRIV bit 8 (0xf4 = 0x1120).
        self.pramin_write32(inst_vram + 0xe4, 0x20);
        self.pramin_write32(inst_vram + 0xe8, u32::from(SCRUB_CHID));
        self.pramin_write32(inst_vram + 0xf4, 0x1120);
        self.pramin_write32(inst_vram + 0xf8, 0x1000_3080);
        self.pramin_write32(inst_vram + 0xfc, 0);
        self.pramin_write32(inst_vram + 0x218, 0);
        self.pramin_write32(inst_vram + 0x220, mb_vram as u32);
        self.pramin_write32(inst_vram + 0x224, (mb_vram >> 32) as u32);
        self.flush_bus();
        if !self.flush_tlb(pde3) {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 8) };
            return;
        }

        let Ok(bind_word) = nv_rs_core::fifo::ccsr_binding(inst_vram, Aperture::Video) else {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 7) };
            return;
        };
        let gpu_id = self.gpu_id;
        let _ = self.bind(gpu_id, u32::from(SCRUB_CHID), bind_word);
        let _ = self.enable(gpu_id, u32::from(SCRUB_CHID));

        self.scrub_ce.inst_vram = inst_vram;
        self.scrub_ce.userd_vram = userd_vram;
        self.scrub_ce.gpfifo_vram = ring_vram;
        self.scrub_ce.pb_vram = ring_vram + 0x1000;
        self.scrub_ce.sem_vram = ring_vram + 0x2000;
        self.scrub_ce.gp_put = 0;
        self.scrub_ce.seq = 0;
        self.scrub_ce.active = true;
        self.scrub_ce.retire_pending = false;

        if runlists.submit_runlist(self, gpu_id, SCRUB_RUNLIST) != status::OK {
            if self.stop_scrub_ce(runlists) {
                unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 8) };
            }
            return;
        }

        // Self-test: push SET_OBJECT(0xC3B5) + 1-word semaphore release (seq=1).
        let seq = 1u32;
        let dwords = unsafe {
            let scratch = &mut *core::ptr::addr_of_mut!(SCRUB_PB_SCRATCH);
            nv_rs_core::gpu::gv100_ce_scrub::encode_init_push(SCRUB_SEM_VA, seq, scratch)
        };
        match dwords {
            Some(n) if n > 0 => {
                if self.scrub_ce_submit(n, seq, 100_000, runlists) == ScrubCeOutcome::Done {
                    self.scrub_ce.seq = seq;
                    unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 0) };
                } else {
                    // Self-test never touched any user VRAM (only internal SCRUB_SEM_VA).
                    // Disable CE scrubber cleanly and fall back to PRAMIN CPU scrub instead of
                    // leaving `retire_pending = true` permanently (fixes #134 after stock unload).
                    self.scrub_ce.active = false;
                    self.scrub_ce.retire_pending = false;
                }
            }
            _ => {
                let _ = self.stop_scrub_ce(runlists);
                self.scrub_ce.active = false;
                self.scrub_ce.retire_pending = false;
                unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 9) };
            }
        }
    }

    /// Reads GV100 PTIMER (`TIMER_HI_REG`/`TIMER_LO_REG`) as a monotonic 64-bit nanosecond clock.
    fn read_ptimer_ns(&self) -> u64 {
        for _ in 0..8 {
            let hi1 = self.rd32(TIMER_HI_REG);
            let lo = self.rd32(TIMER_LO_REG);
            let hi2 = self.rd32(TIMER_HI_REG);
            if hi1 == hi2 {
                return (u64::from(hi1) << 32) | u64::from(lo);
            }
        }
        (u64::from(self.rd32(TIMER_HI_REG)) << 32) | u64::from(self.rd32(TIMER_LO_REG))
    }

    /// Stops, preempts, removes from runlist, and unbinds the internal CE scrubber channel
    /// (`_nv028267rm` sequence) so no in-flight memset can complete late after a failure/timeout.
    /// Rebuilds `SCRUB_RUNLIST` through the complete RM runlist owner (`runlists`) so any
    /// scheduled RM CE3 channels and UVM entries on runlist 7 remain intact.
    ///
    /// Returns `true` only when both `TSG_PREEMPT` and `NV_PFIFO_ENG_RUNLIST(7)` `PENDING` bits
    /// clear, the channel is no longer busy/loaded, and CCSR unbind completes. If any wait
    /// times out with `PENDING` still set, skips CCSR unbind to avoid racing PFIFO runlist
    /// parsing (`NV_PFIFO_INTR_0_BIND_ERROR`), leaves `scrub_ce.retire_pending = true` so
    /// subsequent calls retry retirement and block PRAMIN fallback, and returns `false`.
    #[inline(never)]
    fn stop_scrub_ce(&mut self, runlists: &dyn RunlistOwner) -> bool {
        self.scrub_ce.active = false;
        self.scrub_ce.retire_pending = true;
        let gpu_id = self.gpu_id;
        let _ = self.disable(gpu_id, u32::from(SCRUB_CHID));
        if (self.rd32(TSG_PREEMPT_REG) & (1 << 20)) != 0 {
            let mut cleared = false;
            for _ in 0..50_000 {
                let v = self.rd32(TSG_PREEMPT_REG);
                if v == u32::MAX {
                    break;
                }
                if (v & (1 << 20)) == 0 {
                    cleared = true;
                    break;
                }
                unsafe { nv_rs_os_busy_us(1) };
            }
            if !cleared {
                self.flush_bus();
                unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 0xdead_0002) };
                return false;
            }
        } else {
            let preempt_st = self.preempt_group(gpu_id, u32::from(SCRUB_TSG), true, None);
            if preempt_st != status::OK || (self.rd32(TSG_PREEMPT_REG) & (1 << 20)) != 0 {
                self.flush_bus();
                unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 0xdead_0002) };
                return false;
            }
        }
        let eng_rl_reg = 0x2284u64 + 8 * u64::from(SCRUB_RUNLIST);
        if (self.rd32(eng_rl_reg) & (1 << 20)) != 0 {
            let mut cleared = false;
            for _ in 0..50_000 {
                let v = self.rd32(eng_rl_reg);
                if v == u32::MAX {
                    break;
                }
                if (v & (1 << 20)) == 0 {
                    cleared = true;
                    break;
                }
                unsafe { nv_rs_os_busy_us(1) };
            }
            if !cleared {
                self.flush_bus();
                unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 0xdead_0003) };
                return false;
            }
        }
        let submit_st = runlists.submit_runlist(self, gpu_id, SCRUB_RUNLIST);
        self.runlist_flush(gpu_id);
        if submit_st != status::OK {
            self.flush_bus();
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 0xdead_0003) };
            return false;
        }
        // Poll NV_PFIFO_ENG_RUNLIST(SCRUB_RUNLIST) PENDING bit (bit 20) after submit_runlist
        // so PFIFO finishes latching the updated runlist before we inspect channel status.
        if (self.rd32(eng_rl_reg) & (1 << 20)) != 0 {
            let mut cleared = false;
            for _ in 0..50_000 {
                let v = self.rd32(eng_rl_reg);
                if v == u32::MAX {
                    break;
                }
                if (v & (1 << 20)) == 0 {
                    cleared = true;
                    break;
                }
                unsafe { nv_rs_os_busy_us(1) };
            }
            if !cleared {
                self.flush_bus();
                unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 0xdead_0003) };
                return false;
            }
        }
        // Poll CCSR until BUSY (bit 1) and PBDMA/engine loaded bits (2, 3, 6) clear.
        let mut idle = false;
        for _ in 0..50_000 {
            let ch_flags = nv_rs_core::mmu::gv100_channel::channel_status_flags(
                self.channel_status(gpu_id, u32::from(SCRUB_CHID)),
            );
            if (ch_flags & (2 | 4 | 8 | 64)) == 0 {
                idle = true;
                break;
            }
            unsafe { nv_rs_os_busy_us(1) };
        }
        if !idle {
            self.flush_bus();
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 0xdead_0004) };
            return false;
        }
        let _ = self.unbind(gpu_id, u32::from(SCRUB_CHID));
        self.flush_bus();
        self.scrub_ce.retire_pending = false;
        true
    }

    /// Submits `dwords` already encoded in `SCRUB_PB_SCRATCH` to the internal GV100 CE channel,
    /// rings the GV100 usermode doorbell (`0x810090`), and polls completion semaphore == `seq`.
    #[inline(never)]
    fn scrub_ce_submit(
        &mut self,
        dwords: usize,
        seq: u32,
        timeout_us: u32,
        runlists: &dyn RunlistOwner,
    ) -> ScrubCeOutcome {
        if self.scrub_ce.retire_pending {
            return if self.stop_scrub_ce(runlists) {
                ScrubCeOutcome::Unavailable
            } else {
                ScrubCeOutcome::RetirePending
            };
        }
        if !self.scrub_ce.active || dwords == 0 {
            return ScrubCeOutcome::Unavailable;
        }
        let pb_vram = self.scrub_ce.pb_vram;
        unsafe {
            let scratch = &*core::ptr::addr_of!(SCRUB_PB_SCRATCH);
            for i in 0..dwords {
                self.pramin_write32(pb_vram + (i as u64) * 4, scratch[i]);
            }
        }
        let slot = u64::from(self.scrub_ce.gp_put & (SCRUB_GPFIFO_ENTRIES - 1));
        let gp = nv_rs_core::gpu::gv100_ce_scrub::encode_gpfifo_entry(SCRUB_PB_VA, dwords as u32);
        let gp_off = self.scrub_ce.gpfifo_vram + slot * 8;
        self.pramin_write32(gp_off, gp[0]);
        self.pramin_write32(gp_off + 4, gp[1]);
        let next_put = (self.scrub_ce.gp_put + 1) & (SCRUB_GPFIFO_ENTRIES - 1);
        self.pramin_write32(self.scrub_ce.userd_vram + 0x8c, next_put);
        self.flush_bus();
        self.wr32(USERMODE_DOORBELL_REG, u32::from(SCRUB_CHID));
        self.scrub_ce.gp_put = next_put;

        let sem_vram = self.scrub_ce.sem_vram;
        // Fast non-sleeping poll for small scrubs (<= ~500 us).
        for iter in 0..256u32 {
            if self.pramin_read32(sem_vram) == seq {
                return ScrubCeOutcome::Done;
            }
            if iter >= 32 {
                unsafe { nv_rs_os_busy_us(1) };
            }
        }
        // Yielding poll bounded by GV100 PTIMER (`TIMER_HI`/`TIMER_LO`, ns) so `timeout_us`
        // is honored accurately regardless of kernel HZ without starving a CPU.
        let start_ns = self.read_ptimer_ns();
        let timeout_ns = u64::from(timeout_us).saturating_mul(1_000);
        let safety_ticks = timeout_us.div_ceil(1_000).max(10).saturating_mul(2);
        for _ in 0..safety_ticks {
            unsafe { nv_rs_os_schedule_tick() };
            if self.pramin_read32(sem_vram) == seq {
                return ScrubCeOutcome::Done;
            }
            let elapsed_ns = self.read_ptimer_ns().wrapping_sub(start_ns);
            if elapsed_ns >= timeout_ns {
                break;
            }
        }
        // Fail-closed: stop/preempt/unbind CE scrubber so timed-out work cannot zero live VRAM later.
        crate::rmapi_node::signal_hbm_instability(
            self.gpu_id,
            nv_rs_core::gpu::hbm_clock::HbmBackoffReason::CeTimeout,
        );
        if self.stop_scrub_ce(runlists) {
            unsafe { nv_rs_bringup_note(self.pci, NOTE_SCRUB_CE, 0xdead_0001) };
            ScrubCeOutcome::Unavailable
        } else {
            ScrubCeOutcome::RetirePending
        }
    }

    /// Hardware-zeroes a physical VRAM range `[dst_phys, dst_phys + bytes)` using GV100 CE `0xC3B5`.
    #[inline(never)]
    pub fn scrub_ce_memset_zero(
        &mut self,
        dst_phys: u64,
        bytes: u64,
        runlists: &dyn RunlistOwner,
    ) -> ScrubCeOutcome {
        self.scrub_ce_chunks(bytes, runlists, |done, rem, seq, scratch| {
            nv_rs_core::gpu::gv100_ce_scrub::encode_memset_zero_push(
                dst_phys.wrapping_add(done),
                rem,
                SCRUB_SEM_VA,
                seq,
                scratch,
            )
        })
    }

    /// Hardware-copies `bytes` between physical VRAM addresses using GV100 CE `0xC3B5`.
    #[inline(never)]
    pub fn scrub_ce_copy(
        &mut self,
        dst_phys: u64,
        src_phys: u64,
        bytes: u64,
        runlists: &dyn RunlistOwner,
    ) -> ScrubCeOutcome {
        self.scrub_ce_chunks(bytes, runlists, |done, rem, seq, scratch| {
            nv_rs_core::gpu::gv100_ce_scrub::encode_memcopy_push(
                dst_phys.wrapping_add(done),
                src_phys.wrapping_add(done),
                rem,
                SCRUB_SEM_VA,
                seq,
                scratch,
            )
        })
    }

    /// The scrub CE's chunk loop for [`Self::scrub_ce_memset_zero`] and [`Self::scrub_ce_copy`]: `encode(done, rem,
    /// seq, scratch)` builds the push for the bytes from offset `done` on (`rem` left) and returns its dword count and
    /// the bytes it covers; each push is submitted and waited for before the next.
    fn scrub_ce_chunks(
        &mut self,
        bytes: u64,
        runlists: &dyn RunlistOwner,
        encode: impl Fn(u64, u64, u32, &mut [u32]) -> Option<(usize, u64)>,
    ) -> ScrubCeOutcome {
        if self.scrub_ce.retire_pending {
            return if self.stop_scrub_ce(runlists) {
                ScrubCeOutcome::Unavailable
            } else {
                ScrubCeOutcome::RetirePending
            };
        }
        if !self.scrub_ce.active || bytes == 0 {
            return ScrubCeOutcome::Unavailable;
        }
        let mut rem = bytes;
        while rem > 0 {
            let seq = self.scrub_ce.seq.wrapping_add(1).max(1);
            let encoded = unsafe {
                let scratch = &mut *core::ptr::addr_of_mut!(SCRUB_PB_SCRATCH);
                encode(bytes - rem, rem, seq, scratch)
            };
            let Some((dwords, covered)) = encoded else {
                return ScrubCeOutcome::Unavailable;
            };
            if dwords == 0 || covered == 0 {
                break;
            }
            match self.scrub_ce_submit(dwords, seq, 2_000_000, runlists) {
                ScrubCeOutcome::Done => {}
                other => return other,
            }
            self.scrub_ce.seq = seq;
            rem -= covered;
        }
        ScrubCeOutcome::Done
    }

    /// Returns a per-TSG GR MAIN context buffer in VRAM, initializing it on first use by
    /// copying the immutable FECS-saved golden context image (`gr_ctx_vram`, `_nv033210rm`).
    /// Propagates `NV_ERR_TIMEOUT` (`0x65`) when a timed-out CE scrub/copy cannot be retired so
    /// callers fail channel registration instead of binding a GR channel without its context.
    #[inline(never)]
    /// Writes the shared patch-list header (`_nv033190rm` words + entry count at
    /// +0x10) into a group context copy. Called at promote time and after every
    /// golden-template copy into a slot, since a reactivating copy would
    /// otherwise wipe the header promote wrote.
    fn write_patch_header(&mut self, ctx: u64) {
        if !self.uses_mmu_v1() {
            return;
        }
        let (_, count) = self.legacy_patch;
        if count == 0 {
            return;
        }
        use nv_rs_core::gpu::test_channel_gm200::{header_values, HEADER_WORDS};
        for (&off, value) in HEADER_WORDS.iter().zip(header_values(LEGACY_PATCH_VA)) {
            self.pramin_write32(ctx + off, value);
        }
        self.pramin_write32(ctx + 0x10, count);
        self.flush_bus();
        // Probe (2026-12-22): scan slot image for bundle-CB save words.
        // 0x4d58_0bf0 = first offset of 0x80000030, 0x4d58_0bf1 = count,
        // 0x4d58_0bf2 = first offset of 0x00040450 (creation base word).
        {
            let bytes = self.gr_ctx_sizes[0].size;
            let mut first_sz = 0xffff_ffffu32;
            let mut cnt_sz = 0u32;
            let mut first_base = 0xffff_ffffu32;
            let mut off = 0u64;
            while off + 4 <= bytes {
                let w = self.pramin_read32(ctx + off);
                if w == 0x8000_0030 {
                    if first_sz == 0xffff_ffff {
                        first_sz = off as u32;
                    }
                    cnt_sz += 1;
                } else if w == 0x0004_0450 && first_base == 0xffff_ffff {
                    first_base = off as u32;
                }
                off += 4;
            }
            unsafe {
                nv_rs_bringup_note(self.pci, 0x4d58_0bf0, first_sz);
                nv_rs_bringup_note(self.pci, 0x4d58_0bf1, cnt_sz);
                nv_rs_bringup_note(self.pci, 0x4d58_0bf2, first_base);
            }
        }
    }

    pub fn gr_context_buffer_for_group(
        &mut self,
        group_id: u32,
        runlists: &dyn RunlistOwner,
    ) -> Result<(u64, u64), NvStatus> {
        let main_sz = self.gr_ctx_sizes[0].size;
        if self.gr_ctx_vram == 0 || main_sz == 0 {
            return Ok((0, 0));
        }
        for slot in self.tsg_gr_ctxs.iter() {
            if slot.active && slot.group_id == group_id {
                return Ok((slot.vram, main_sz));
            }
        }
        // Resolve any already-pending CE retirement BEFORE selecting an inactive cached slot
        // or allocating fresh VRAM from the monotonic internal arena.
        if self.scrub_ce.retire_pending && !self.stop_scrub_ce(runlists) {
            return Err(NvStatus(0x65));
        }
        if let Some(pos) = self
            .tsg_gr_ctxs
            .iter()
            .position(|s| !s.active && s.vram != 0)
            .or_else(|| self.tsg_gr_ctxs.iter().position(|s| !s.active))
        {
            let vram = if self.tsg_gr_ctxs.as_slice()[pos].vram != 0 {
                self.tsg_gr_ctxs.as_slice()[pos].vram
            } else {
                match self.alloc_vram(main_sz, 0x1000) {
                    Some(v) => v,
                    None => return Err(status::NO_MEMORY),
                }
            };
            match self.scrub_ce_copy(vram, self.gr_ctx_vram, main_sz, runlists) {
                ScrubCeOutcome::Done => unsafe { nv_rs_bringup_note(self.pci, 0x4d58_0016, 0) },
                ScrubCeOutcome::Unavailable => {
                    unsafe { nv_rs_bringup_note(self.pci, 0x4d58_0016, 1) };
                    self.pramin_copy(vram, self.gr_ctx_vram, main_sz);
                    self.flush_bus();
                }
                ScrubCeOutcome::RetirePending => {
                    // Quarantine only this destination that actually received a submitted copy
                    // whose CE retirement failed.
                    self.tsg_gr_ctxs.as_mut_slice()[pos].vram = 0;
                    return Err(NvStatus(0x65));
                }
            }
            self.write_patch_header(vram);
            unsafe {
                nv_rs_bringup_note(self.pci, 0x4d58_0014, (vram >> 12) as u32);
                nv_rs_bringup_note(self.pci, 0x4d58_0015, group_id);
            }
            self.tsg_gr_ctxs.as_mut_slice()[pos] = TsgGrCtx {
                active: true,
                group_id,
                vram,
            };
            return Ok((vram, main_sz));
        }
        let vram = match self.alloc_vram(main_sz, 0x1000) {
            Some(v) => v,
            None => return Err(status::NO_MEMORY),
        };
        match self.scrub_ce_copy(vram, self.gr_ctx_vram, main_sz, runlists) {
            ScrubCeOutcome::Done => unsafe { nv_rs_bringup_note(self.pci, 0x4d58_0016, 0) },
            ScrubCeOutcome::Unavailable => {
                unsafe { nv_rs_bringup_note(self.pci, 0x4d58_0016, 1) };
                self.pramin_copy(vram, self.gr_ctx_vram, main_sz);
                self.flush_bus();
            }
            ScrubCeOutcome::RetirePending => return Err(NvStatus(0x65)),
        }
        self.write_patch_header(vram);
        unsafe {
            nv_rs_bringup_note(self.pci, 0x4d58_0014, (vram >> 12) as u32);
            nv_rs_bringup_note(self.pci, 0x4d58_0015, group_id);
        }
        let _ = self.tsg_gr_ctxs.push(TsgGrCtx {
            active: true,
            group_id,
            vram,
        });
        Ok((vram, main_sz))
    }

    /// Returns `(va, phys, size)` triples for the 3 global GR circular buffers
    /// (`BUNDLE_CB`, `PAGEPOOL`, `ATTRIBUTE_CB`) referenced by the saved golden context.
    /// Zeroed VRAM from the internal arena (Maxwell UVM page tables).
    pub fn alloc_vram_zeroed(&mut self, bytes: u64) -> Option<u64> {
        let phys = self.alloc_vram(bytes, 0x1000)?;
        // A page table is published only once the clear is confirmed: a reused
        // page could otherwise keep old entries.
        if self.pramin_zero_checked(phys, bytes).is_err() || self.flush_bus_checked().is_err() {
            self.free_vram(phys, bytes);
            return None;
        }
        Some(phys)
    }

    /// One 64-bit VRAM write through PRAMIN.
    pub fn vram_write64(&self, phys: u64, value: u64) {
        self.pramin_write64(phys, value);
    }

    /// One 64-bit VRAM read through PRAMIN.
    pub fn vram_read64(&self, phys: u64) -> Result<u64, NvStatus> {
        self.pramin_read64_checked(phys)
    }

    /// A bring-up note on this GPU (diagnostics).
    pub fn note(&self, id: u32, value: u32) {
        if !self.pci.is_null() {
            unsafe { nv_rs_bringup_note(self.pci, id, value) };
        }
    }

    /// The Maxwell-gen2 runtime path: 2-level MMU v1 page tables, the GM200 RAMFC,
    /// USERD prealloc, PTOP runlists and the shared GR patch list. GM200 (Tesla M40) and
    /// GM204 (GTX 970) have both been run on it; GM107 keeps the pre-existing path because
    /// its instance block has no per-VASpace 64 KiB big-page bit (`_nv040836rm`).
    ///
    /// This one predicate selects the gk110 TSG runlist layout, the `_nv040207rm` channel
    /// enable (CCSR bit 10) and the CE0/CE1 hardware preempt, so gating it to `Gm200` alone
    /// left GM204 submitting v1 TSG entries that PFIFO never retired (0x2284 PENDING stuck).
    pub fn uses_mmu_v1(&self) -> bool {
        matches!(self.arch_mode, EngineArchMode::Maxwell(chip) if chip.is_maxwell_gen2())
    }

    /// Maxwell: the shared patch list page `(va, phys)`.
    pub fn legacy_patch_page(&self) -> Option<(u64, u64)> {
        (self.uses_mmu_v1() && self.legacy_patch.1 != 0)
            .then_some((LEGACY_PATCH_VA, self.legacy_patch.0))
    }

    /// Maxwell: after golden creation, the global buffers' runtime VAs and the
    /// patch list that commits them (580 `_nv033771rm` patch mode, as the test
    /// channel), shared by every runtime context. Notes 0x4d58_0001..3.
    /// Returns false (publishing nothing) unless both the globals and the patch
    /// list are available; GM200 then stays inactive.
    #[inline(never)]
    fn legacy_runtime_ctx_setup(
        &mut self,
        m: &nv_rs_core::gpu::golden_channel_gm200::Backings,
    ) -> bool {
        let page = |b: u64| b.div_ceil(0x1000) * 0x1000;
        let bundle_va = LEGACY_GLOBALS_VA;
        // The FE's global bundle address space reaches 0x1e100+ (activation
        // writes) — map the full span, and place pagepool/attrib beyond it.
        let bundle_span = page(u64::from(GOLDEN_BUNDLE_CB_SIZE)).max(page(m.bundle_bytes));
        let pagepool_va = (bundle_va + bundle_span + 0xffff) & !0xffff;
        let attrib_va = (pagepool_va + page(m.pagepool_bytes) + 0xffff) & !0xffff;
        if m.bundle == 0
            || m.pagepool == 0
            || m.attrib == 0
            || attrib_va + page(m.attrib_bytes) > LEGACY_GLOBALS_END
        {
            return false;
        }
        let globals = [
            (bundle_va, m.bundle, bundle_span),
            (pagepool_va, m.pagepool, page(m.pagepool_bytes)),
            (attrib_va, m.attrib, page(m.attrib_bytes)),
        ];
        // MMU debug write/read buffers (nouveau gm200_fb_init: 0x100cc8 = wr,
        // 0x100ccc = rd, 4 KiB each in VRAM), unset on the legacy path.
        if self.rd32(0x10_0cc8) == 0 {
            if let (Some(wr), Some(rd)) = (
                self.alloc_vram(0x1000, 0x1000),
                self.alloc_vram(0x1000, 0x1000),
            ) {
                self.pramin_zero(wr, 0x1000);
                self.pramin_zero(rd, 0x1000);
                self.wr32(0x10_0cc8, (wr >> 8) as u32);
                self.wr32(0x10_0ccc, (rd >> 8) as u32);
            }
        }
        let Some(patch) = self.alloc_vram_zeroed(0x1000) else {
            return false;
        };
        let buffers = nv_rs_core::gpu::gr_golden_gm200::Buffers {
            pagepool_va,
            pagepool_bytes: m.pagepool_bytes,
            bundle_va,
            attrib_va,
        };
        let count = nv_rs_core::gpu::test_channel_gm200::write_patch(self, patch, &buffers);
        if count == 0 || self.flush_bus_checked().is_err() {
            self.free_vram(patch, 0x1000);
            return false;
        }
        self.legacy_globals = globals;
        self.legacy_patch = (patch, count);
        unsafe {
            nv_rs_bringup_note(self.pci, 0x4d58_0001, count);
            nv_rs_bringup_note(self.pci, 0x4d58_0002, (m.attrib_bytes >> 12) as u32);
            nv_rs_bringup_note(self.pci, 0x4d58_0003, (patch >> 12) as u32);
        }
        true
    }

    pub fn global_ctx_buffers_phys(&self) -> [(u64, u64, u64); 3] {
        if self.uses_mmu_v1() {
            return self.legacy_globals;
        }
        let attrib_bytes = u64::from(GOLDEN_ATTRIB_CB_SIZE).div_ceil(0x1000) * 0x1000;
        [
            (
                GOLDEN_BUNDLE_CB_VA,
                self.bundle_cb_phys,
                u64::from(GOLDEN_BUNDLE_CB_SIZE),
            ),
            (GOLDEN_PAGEPOOL_VA, self.pagepool_phys, GOLDEN_PAGEPOOL_SIZE),
            (GOLDEN_ATTRIB_CB_VA, self.attrib_cb_phys, attrib_bytes),
        ]
    }

    #[inline(never)]
    pub fn deactivate(&mut self) {
        self.scrub_ce.active = false;
        self.scrub_ce.retire_pending = false;
        self.restore_bar1_extended_pde1();
        self.disable_replayable_fault_buffer();
        self.disarm_pgraph_irq();
        if self.active && !self.pci.is_null() {
            // Exact `_nv028267rm` teardown order (0x20 -> 0x10 -> 0x08/0x04 -> 0x01):
            // 1. Disable all channels ever bound/enabled (`0x800004 + 8*ch |= 0x800`).
            for &ch in self.tracked_channels.as_slice() {
                let reg = CCSR_BASE + 4 + 8 * u64::from(ch);
                let cur = self.rd32(reg);
                self.wr32(reg, cur | 0x800);
            }
            // 2. Preempt all TSGs ever scheduled (`_nv040364rm` + `_nv028338rm`:
            //    write `0x2634 = 0x0100_0000 | tsg`, poll `0x2634 & (1 << 20) == 0`).
            for &entry in self.tracked_tsgs.as_slice() {
                if !self.arch_mode.is_pascal() && matches!(entry.runlist, 1..=5) {
                    continue;
                }
                self.wr32(TSG_PREEMPT_REG, 0x0100_0000 | (entry.tsg_id & 0xfff));
                for _ in 0..50_000 {
                    let v = self.rd32(TSG_PREEMPT_REG);
                    if v == u32::MAX || v & (1 << 20) == 0 {
                        break;
                    }
                    unsafe { nv_rs_os_busy_us(1) };
                }
            }
            // 3. Stop & drain all used runlists (`_nv028277rm` + `_nv028181rm` + `_nv028101rm`):
            //    disable scheduling (`0x2630`), submit empty runlists (`entries = 0`),
            //    runlist preempt (`0x2638 = mask`, poll `0x2638 & mask == 0`), re-enable `0x2630`.
            if self.used_runlists != 0 {
                let sched = self.rd32(SCHED_DISABLE_REG);
                if sched != u32::MAX {
                    self.wr32(SCHED_DISABLE_REG, sched | self.used_runlists);
                    for rl in 0..MAX_RUNLISTS {
                        if (self.used_runlists >> rl) & 1 != 0 {
                            let idx = usize::from(self.runlist_flip[rl]);
                            let buf = self.runlist_bufs[rl][idx];
                            self.flush_bus();
                            self.wr32(RUNLIST_BASE_REG, (buf >> 12) as u32);
                            self.wr32(RUNLIST_SUBMIT_REG, (rl as u32) << 20);
                            self.runlist_flip[rl] ^= 1;
                        }
                    }
                    self.wr32(RUNLIST_PREEMPT_REG, self.used_runlists);
                    for _ in 0..50_000 {
                        let v = self.rd32(RUNLIST_PREEMPT_REG);
                        if v == u32::MAX || v & self.used_runlists == 0 {
                            break;
                        }
                        unsafe { nv_rs_os_busy_us(1) };
                    }
                    let sched = self.rd32(SCHED_DISABLE_REG);
                    if sched != u32::MAX {
                        self.wr32(SCHED_DISABLE_REG, sched & !self.used_runlists);
                    }
                }
            }
            // 4. Unbind all channels ever bound (`_nv027719rm`: `0x800000 + 8*ch = 0`).
            for &ch in self.tracked_channels.as_slice() {
                self.wr32(CCSR_BASE + 8 * u64::from(ch), 0);
            }
            // If a replayable MMU fault (NV_PMC_INTR_0 bit 9 = 0x200) is pending, cancel
            // all stalled replayable faults globally (`REPLAY_CANCEL_GLOBAL` = 4 << 3) so
            // PGRAPH can drain and `gr_unload` never times out.
            let pmc0 = self.rd32(0x100);
            if pmc0 != u32::MAX && (pmc0 & 0x200) != 0 {
                for _ in 0..10_000 {
                    let v = self.rd32(0x10_0c80);
                    if v == u32::MAX || (v & 0x00ff_0000) != 0 {
                        break;
                    }
                }
                self.wr32(0x10_0cb8, 0);
                self.wr32(0x10_0cec, 0);
                // TRIGGER | ALL_VA | ALL_PDB | REPLAY_CANCEL_GLOBAL (4<<3) | SYS_MEMBAR | ACK_GLOBALLY
                self.wr32(0x10_0cbc, 0x8000_00e3);
                for _ in 0..10_000 {
                    let v = self.rd32(0x10_0c80);
                    if v == u32::MAX || (v & 0x8000) != 0 {
                        break;
                    }
                }
            }
            // If a non-replayable HUB MMU fault (`0x100e60` VALID bit 31) or a stuck TSG
            // preempt (`0x2634` PENDING bit 20) is latched, reset CE0..CE8 via `NV_PMC_ENABLE`
            // and clear PFIFO/PBDMA/MMU fault status so PMU unbind (`_nv052303rm`) and ACR
            // WPR unlock never time out and leave BAR0 leaked across module reloads.
            let fstat = self.rd32(0x10_0e60);
            let tsg_preempt = self.rd32(TSG_PREEMPT_REG);
            if (fstat != u32::MAX && (fstat & 0x8000_0000) != 0)
                || (tsg_preempt != u32::MAX && (tsg_preempt & (1 << 20)) != 0)
            {
                const PMC_ENABLE_ALL_CE: u32 = (1 << 6)
                    | (1 << 7)
                    | (1 << 9)
                    | (1 << 10)
                    | (1 << 11)
                    | (1 << 21)
                    | (1 << 22)
                    | (1 << 23)
                    | (1 << 24);
                let pmc = self.rd32(0x200);
                self.wr32(0x200, pmc & !PMC_ENABLE_ALL_CE);
                let _ = self.rd32(0x200);
                unsafe { nv_rs_os_busy_us(20) };
                self.wr32(0x200, pmc | PMC_ENABLE_ALL_CE);
                let _ = self.rd32(0x200);
                unsafe { nv_rs_os_busy_us(20) };
            }
            self.clear_pfifo_pbdma_intrs();
            // Acknowledge any pending FIFO runlist/PGRAPH interrupts so PGRAPH can go idle.
            let rl_evt = self.rd32(0x2a00);
            if rl_evt != 0 {
                self.wr32(0x2a00, rl_evt);
            }
            let gr_intr = self.rd32(0x40_0100);
            if gr_intr != 0 {
                self.wr32(0x40_0100, gr_intr);
            }
            let _ = self.rd32(0x2100);
            self.flush_bus();
            let _ = nv_rs_core::gpu::gr_golden::wait_gr_idle(self);
        }
        self.disarm_pgraph_irq();
        // Keep `bound_irq_handle` intact across deactivate/reactivate: `irq_adapter`
        // keeps `owner->context` bound to this `LiveEngine` slot and returns `-EBUSY`
        // on a second `nv_rs_irq_bind()` for the same handle (`arm_pgraph_irq` compares
        // `self.bound_irq_handle == raw`).
        if !self.pci.is_null() {
            for peer_id in 0..8usize {
                let slot = self.p2p_peers[peer_id];
                if slot.remote_gpu_id != 0 {
                    if slot.is_nvlink {
                        nv_rs_core::gpu::nvlink_gv100::clear_hshub_peer(self, peer_id as u8);
                    } else {
                        self.destroy_p2p_mailbox_slot(peer_id as u8);
                    }
                }
            }
        }
        for slot in self.p2p_peers.iter_mut() {
            unsafe { core::ptr::write_volatile(slot, P2pPeerSlot::empty()) };
        }
        self.nvlink_ready = false;
        self.nvlink_phy_init_done = false;
        for link in self.nvlink_links.iter_mut() {
            unsafe {
                core::ptr::write_volatile(
                    link,
                    nv_rs_core::gpu::nvlink::NvlinkLiveLinkInfo {
                        active: false,
                        remote_gpu_id: 0,
                        remote_link: 0,
                    },
                );
            }
        }
        self.used_runlists = 0;
        self.clear_and_free();
        self.clear_pfifo_pbdma_intrs();
        if let Err(error) = self.restore_pascal_userd_bar1() {
            unsafe { nv_rs_bringup_note(self.pci, 0x4c47_0076, error as u32) };
        }
        self.active = false;
        self.gr_ctx_vram = 0;
        self.bundle_cb_phys = 0;
        self.pagepool_phys = 0;
        self.attrib_cb_phys = 0;
        // Arena-owned addresses and cached topology do not outlive this owner.
        self.userd_prealloc = 0;
        self.userd_bytes = 0;
        self.userd_bar1_va = 0;
        self.legacy_globals = [(0, 0, 0); 3];
        self.legacy_patch = (0, 0);
        self.ptop_runlists = None;
        self.bar1_identity_base = 0;
        self.bar1_identity_bytes = 0;
        // Stock `kbusDestroyBar1`/`_nv039466rm`: unbind the page table it created.
        if self.bar1_v1_inst != 0 {
            self.wr32(0x1704, 0);
        }
        self.bar1_v1_inst = 0;
        self.bar1_v1_pdb = 0;
        self.bar1_v1_cursor = 0;
        self.bar1_v1_end = 0;
        self.bar1_v1_pt = [0; 8];
        self.rm_default_pdb = 0;
        self.last_map_unconfirmed = false;
        self.last_map_touched_ptes = false;
        if self.pascal_userd_bar1.is_none() {
            self.gpu_id = 0;
        }
        self.pci = core::ptr::null_mut();
    }

    /// Clears one GV100 hardware PCIe P2P Mailbox peer slot (`_nv018452rm`
    /// `busDestroyMailbox_GP100`/`GV100`).
    #[inline(never)]
    pub fn destroy_p2p_mailbox_slot(&self, peer_id: u8) {
        if self.pci.is_null() || peer_id >= 8 {
            return;
        }
        let off = u64::from(peer_id) * 0x40;
        self.wr32(0x13_9048 + off, 0);
        self.wr32(0x13_904c + off, 0);
        self.wr32(0x13_9050 + off, 0);
        self.wr32(0x13_9054 + off, 0);
        self.wr32(0x13_9058 + off, 0);
        self.wr32(0x13_905c + off, 0);
        self.wr32(0x13_92fc + off, 0);
        self.wr32(0x13_9300 + off, 0);
        self.wr32(0x13_9064 + off, 0x7_ffff);
    }

    /// Issues an architecture-exact GPU MMU TLB invalidate + FB flush:
    /// - Maxwell (`GM107`–`GM206`): `_nv040940rm` + `_nv040663rm` (`0x100cb8` only, never `0x100cec`).
    /// - Pascal (`GP100`–`GP108`): `_nv040941rm` + `_nv040663rm` (`0x100cb8` + `0x100cec`).
    /// - Volta (`GV100`): existing exact GV100 sequence (unchanged).
    /// Invalidates the hardware MMU TLB for `pdb_phys`, propagating any PCI read/write,
    /// bus-flush, or hardware acknowledgement timeout error.
    #[inline(never)]
    pub fn flush_tlb_checked(&mut self, pdb_phys: u64) -> Result<(), NvStatus> {
        if !self.active || self.pci.is_null() || pdb_phys == 0 {
            self.note(
                0x4d58_008b,
                if !self.active {
                    3
                } else if self.pci.is_null() {
                    4
                } else {
                    5
                },
            );
            return Err(status::INVALID_STATE);
        }
        let pdb_in_vram = pdb_phys >= self.vram_floor
            && pdb_phys < self.vram_floor.saturating_add(512 * 1024 * 1024);
        let pdb_is_sysmem = !pdb_in_vram;
        match self.arch_mode {
            EngineArchMode::Maxwell(_) => {
                let ops = mmu_v1::encode_tlb_invalidate_mmio(mmu_v1::TlbInvalidateParams {
                    pdb_phys,
                    pdb_is_sysmem,
                    all_va: true,
                    all_pdb: true,
                    hubtlb_only: false,
                    sys_membar: true,
                    ack_type: 1,
                });
                // Stock order: `_nv040639rm` (PRI FIFO space), then the writes and the
                // `PRI_FIFO_EMPTY` wait of `_nv040663rm`.
                self.poll_mmu_ctrl_checked(mmu_v1::invalidate_space)?;
                for op in ops {
                    if let Err(e) = self.exec_legacy_mmio_checked(op) {
                        self.note(0x4d58_008b, 1);
                        self.note(0x4d58_008c, e.0);
                        return Err(e);
                    }
                }
                if let Err(e) = self.flush_bus_checked() {
                    self.note(0x4d58_008b, 2);
                    self.note(0x4d58_008c, e.0);
                    return Err(e);
                }
                return Ok(());
            }
            EngineArchMode::Pascal(_) => {
                let ops =
                    mmu_v2_pascal::encode_tlb_invalidate_mmio(mmu_v2_pascal::TlbInvalidateParams {
                        pdb_phys,
                        pdb_is_sysmem,
                        all_va: true,
                        all_pdb: true,
                        replay_mode: 0,
                        sys_membar: true,
                        ack_type: 1,
                        cache_level: 0,
                    });
                if unsafe { nv_rs_pascal_tlb_ack() } != 0 {
                    // `pascal_tlb_ack`: the same three writes, with the waits nouveau and the
                    // BAR1 invalidate here use (space before, PRI_FIFO_EMPTY set after); the
                    // legacy poll below waits for bit 15 clear, which an idle MMU never shows.
                    self.poll_mmu_ctrl_checked(mmu_v2_pascal::invalidate_space)?;
                    for op in &ops[..3] {
                        self.exec_legacy_mmio_checked(*op)?;
                    }
                    self.poll_mmu_ctrl_checked(mmu_v2_pascal::invalidate_done)?;
                    self.flush_bus_checked()?;
                    return Ok(());
                }
                for op in ops {
                    self.exec_legacy_mmio_checked(op)?;
                }
                self.flush_bus_checked()?;
                return Ok(());
            }
            EngineArchMode::VoltaGv100 | EngineArchMode::GspRm(_) => {}
        }
        let mut ready = false;
        for _ in 0..10_000 {
            let v = self.pci_read32_checked(0x10_0c80)?;
            if v == u32::MAX {
                return Err(status::INVALID_STATE);
            }
            if v & 0x00ff_0000 != 0 {
                ready = true;
                break;
            }
        }
        if !ready {
            return Err(status::TIMEOUT);
        }
        let lo = (((pdb_phys >> 12) as u32) << 4) | 0x2;
        let hi = ((pdb_phys >> 40) & 0xf_ffff) as u32;
        self.pci_write32_checked(0x10_0cb8, lo)?;
        self.pci_write32_checked(0x10_0cec, hi)?;
        self.pci_write32_checked(0x10_0cbc, 0x8000_00c3)?;
        let mut acked = false;
        for _ in 0..10_000 {
            let v = self.pci_read32_checked(0x10_0c80)?;
            if v == u32::MAX {
                return Err(status::INVALID_STATE);
            }
            if v & 0x8000 != 0 {
                acked = true;
                break;
            }
        }
        if !acked {
            return Err(status::TIMEOUT);
        }
        // GV100 requires 2 post-invalidate membars to flush HSHUB (`uvm_volta.c:73-76`, bug 1975028).
        self.flush_bus_checked()?;
        self.flush_bus_checked()?;
        Ok(())
    }

    #[inline(never)]
    #[must_use]
    pub fn flush_tlb(&mut self, pdb_phys: u64) -> bool {
        self.flush_tlb_checked(pdb_phys).is_ok()
    }

    /// Executes one `legacy_hal::MmioOp` against this GPU's BAR0 space with checked PCI I/O.
    #[inline(never)]
    fn exec_legacy_mmio_checked(&self, op: MmioOp) -> Result<u32, NvStatus> {
        match op {
            MmioOp::Write32 { reg, val } => {
                self.pci_write32_checked(u64::from(reg), val)?;
                Ok(0)
            }
            MmioOp::Read32 { reg } => {
                let v = self.pci_read32_checked(u64::from(reg))?;
                if v == u32::MAX {
                    return Err(status::INVALID_STATE);
                }
                Ok(v)
            }
            MmioOp::Poll32 { reg, mask, expect } => {
                for _ in 0..10_000 {
                    let v = self.pci_read32_checked(u64::from(reg))?;
                    if v == u32::MAX {
                        return Err(status::INVALID_STATE);
                    }
                    if (v & mask) == expect {
                        return Ok(v);
                    }
                }
                Err(status::TIMEOUT)
            }
        }
    }

    /// Reads `NV_PFB_PRI_MMU_CTRL` until `ready` (at most 10 000 reads), propagating PCI
    /// read errors and `u32::MAX` bus-loss reads as distinct statuses from `TIMEOUT`.
    fn poll_mmu_ctrl_checked(&self, ready: fn(u32) -> bool) -> Result<(), NvStatus> {
        for _ in 0..10_000 {
            let v = self.pci_read32_checked(u64::from(mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL))?;
            if v == u32::MAX {
                return Err(status::INVALID_STATE);
            }
            if ready(v) {
                return Ok(());
            }
        }
        Err(status::TIMEOUT)
    }

    /// Reads `NV_PFB_PRI_MMU_CTRL` until `ready` (at most 10 000 reads, as the legacy poll).
    fn poll_mmu_ctrl(&self, ready: fn(u32) -> bool) -> bool {
        self.poll_mmu_ctrl_checked(ready).is_ok()
    }

    /// Executes one `legacy_hal::MmioOp` against this GPU's BAR0 space.
    #[inline(never)]
    fn exec_legacy_mmio(&self, op: MmioOp) -> u32 {
        match op {
            MmioOp::Write32 { reg, val } => {
                self.wr32(u64::from(reg), val);
                0
            }
            MmioOp::Read32 { reg } => self.rd32(u64::from(reg)),
            MmioOp::Poll32 { reg, mask, expect } => {
                let mut v = 0u32;
                for _ in 0..10_000 {
                    v = self.rd32(u64::from(reg));
                    if v == u32::MAX || (v & mask) == expect {
                        break;
                    }
                }
                v
            }
        }
    }

    /// Byte-wise volatile reset of MIG and PMU loop state (avoids LLVM `memset`/`memcpy` GOT relocs).
    #[inline(never)]
    fn reset_mig_and_pmu_defaults(&mut self, active_fan: bool) {
        self.mig_mgr.hw_supported = false;
        self.mig_mgr.mig_enabled = false;
        self.mig_mgr.static_info_ready = false;
        self.mig_mgr.active_swizzle_mask = 0;
        self.mig_mgr.used_mem_slices = 0;
        self.mig_mgr.instance_count = 0;
        self.mig_mgr.ci_count = 0;
        for inst in self.mig_mgr.instances.iter_mut() {
            unsafe { core::ptr::write_volatile(&mut inst.valid, false) };
        }
        for ci in self.mig_mgr.compute_instances.iter_mut() {
            unsafe { core::ptr::write_volatile(&mut ci.valid, false) };
        }
        self.clock_perf.current_pstate = 0;
        for c in self.clock_perf.perf_counters.iter_mut() {
            unsafe { core::ptr::write_volatile(c, 0) };
        }
        self.power_policy.disabled = false;
        self.power_policy.policy_type = 1;
        self.power_policy.limit_mw = self.power_policy.default_limit_mw;
        self.fan_policy = if active_fan {
            FanPolicyState::active_default()
        } else {
            FanPolicyState::passive_board()
        };
        self.last_throttle = ThermalThrottleLevel::Nominal;
    }

    fn wait_pascal_bar1_bind(&self) -> bool {
        use nv_rs_core::mmu::bar1_setup::BIND_STATUS;

        for _ in 0..1000 {
            let Some(word) = self.read_pascal_register(BIND_STATUS) else {
                return false;
            };
            if word & 3 == 0 {
                return true;
            }
            unsafe { nv_rs_os_busy_us(1) };
        }
        false
    }

    fn restore_pascal_userd_bar1(&mut self) -> Result<(), i32> {
        use nv_rs_core::{fifo::load::BAR1_USERD_BASE, mmu::bar1_setup::BAR1_BLOCK};

        let Some(binding) = self.pascal_userd_bar1.as_mut() else {
            return Ok(());
        };
        binding.ready = false;
        let binding = *binding;
        let userd = self.write_pascal_register(u64::from(BAR1_USERD_BASE), binding.previous_userd);
        let block = self.write_pascal_register(u64::from(BAR1_BLOCK), binding.previous_block);
        userd.and(block)?;
        if !self.pascal_userd_registers_restored() {
            return Err(-5);
        }
        self.flush_pascal_bar1()?;
        self.pascal_userd_bar1 = None;
        Ok(())
    }

    fn pascal_userd_registers_restored(&self) -> bool {
        use nv_rs_core::{fifo::load::BAR1_USERD_BASE, mmu::bar1_setup::BAR1_BLOCK};

        self.pascal_userd_bar1.is_some_and(|binding| {
            self.wait_pascal_bar1_bind()
                && self.read_pascal_register(BAR1_BLOCK) == Some(binding.previous_block)
                && self.read_pascal_register(BAR1_USERD_BASE) == Some(binding.previous_userd)
        })
    }

    fn read_pci_checked(&self, reg: u64) -> Option<u32> {
        let mut value = 0;
        (!self.pci.is_null() && unsafe { nv_rs_pci_read32(self.pci, reg, &mut value) } == 0)
            .then_some(value)
    }

    fn read_pascal_register(&self, reg: u32) -> Option<u32> {
        self.read_pci_checked(u64::from(reg))
            .filter(|&value| value != u32::MAX && value >> 20 != 0xbad)
    }

    fn write_pascal_register(&self, reg: u64, value: u32) -> Result<(), i32> {
        if self.pci.is_null() {
            return Err(-19);
        }
        match unsafe { nv_rs_pci_write32(self.pci, reg, value) } {
            0 => Ok(()),
            error => Err(error),
        }
    }

    fn flush_pascal_bar1(&self) -> Result<(), i32> {
        self.write_pascal_register(BUS_FLUSH_REG, 1)?;
        for _ in 0..10_000 {
            let value = self.read_pascal_register(BUS_FLUSH_REG as u32).ok_or(-5)?;
            if value & 3 == 0 {
                return Ok(());
            }
        }
        Err(-110)
    }

    #[inline(never)]
    fn pramin_read32_checked(&self, phys: u64) -> Option<u32> {
        let _win_guard = PraminWinGuard::acquire();
        let saved = self.read_pascal_register(PRAMIN_WIN_REG as u32)?;
        let window = (phys >> 16) as u32;
        let word = self
            .write_pascal_register(PRAMIN_WIN_REG, window)
            .ok()
            .filter(|_| self.read_pascal_register(PRAMIN_WIN_REG as u32) == Some(window))
            .and_then(|_| self.read_pci_checked(PRAMIN_BASE + (phys & 0xffff)));
        self.write_pascal_register(PRAMIN_WIN_REG, saved).ok()?;
        (self.read_pascal_register(PRAMIN_WIN_REG as u32) == Some(saved))
            .then_some(word)
            .flatten()
    }

    #[inline(never)]
    fn pramin_zero_pascal_checked(&self, phys: u64, bytes: u64) -> Result<(), i32> {
        let _win_guard = PraminWinGuard::acquire();
        let saved = self.read_pascal_register(PRAMIN_WIN_REG as u32).ok_or(-5)?;
        let result = (|| {
            let mut selected = None;
            for offset in (0..bytes).step_by(4) {
                let address = phys + offset;
                let window = (address >> 16) as u32;
                if selected != Some(window) {
                    self.write_pascal_register(PRAMIN_WIN_REG, window)?;
                    if self.read_pascal_register(PRAMIN_WIN_REG as u32) != Some(window) {
                        return Err(-5);
                    }
                    selected = Some(window);
                }
                self.write_pascal_register(PRAMIN_BASE + (address & 0xffff), 0)?;
            }
            Ok(())
        })();
        self.write_pascal_register(PRAMIN_WIN_REG, saved)?;
        if self.read_pascal_register(PRAMIN_WIN_REG as u32) != Some(saved) {
            return Err(-5);
        }
        result
    }

    /// Wait for usable MMU register state and bounded queue progress.
    fn wait_pascal_mmu(&self, mask: u32) -> Result<(), i32> {
        for _ in 0..10_000 {
            let state = self
                .read_pascal_register(mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL)
                .ok_or(-5)?;
            if state & mask != 0 {
                return Ok(());
            }
            unsafe { nv_rs_os_busy_us(1) };
        }
        Err(-110)
    }

    /// Publish this BAR's new, VRAM-backed root to the HUB TLB before CPU access.
    #[inline(never)]
    fn invalidate_pascal_bar1(&self, table: u64) -> Result<(), i32> {
        self.wait_pascal_mmu(0x00ff_0000)?;
        let ops = mmu_v2_pascal::encode_tlb_invalidate_mmio(mmu_v2_pascal::TlbInvalidateParams {
            pdb_phys: table,
            pdb_is_sysmem: false,
            all_va: true,
            all_pdb: false,
            replay_mode: 0,
            sys_membar: true,
            ack_type: 1,
            cache_level: 0,
        });
        for op in &ops[..3] {
            let MmioOp::Write32 { reg, mut val } = *op else {
                return Err(-22);
            };
            if reg == mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE {
                val |= 1 << 2; // HUB_ONLY (BAR address space)
            }
            let rc = unsafe { nv_rs_pci_write32(self.pci, u64::from(reg), val) };
            if rc != 0 {
                return Err(rc);
            }
        }
        self.wait_pascal_mmu(1 << 15)?;
        self.flush_pascal_bar1()
    }

    /// Verify the reserved pool before making a BAR1 USERD base visible to PFIFO.
    #[inline(never)]
    fn bind_pascal_userd_bar1(&mut self, data: u64, bytes: u64) -> Result<(), i32> {
        use nv_rs_core::gpu::legacy_hal::mmu_v2_pascal::Bar1VramSpan as Span;
        use nv_rs_core::mmu::{bar1_setup::BAR1_BLOCK, ramin};

        let reg = u64::from(BAR1_BLOCK);
        let previous = self.read_pascal_register(BAR1_BLOCK).ok_or(-5)?;
        let userd_reg = u64::from(nv_rs_core::fifo::load::BAR1_USERD_BASE);
        let previous_userd = self.read_pascal_register(userd_reg as u32).ok_or(-5)?;
        if self.pascal_userd_bar1.is_some()
            || previous & (1 << 31) != 0
            || previous_userd & (1 << 28) != 0
            || !self.wait_pascal_bar1_bind()
        {
            return Err(-16);
        }
        let mut aperture = 0;
        if unsafe { nv_rs_pci_bar1_bytes(self.pci, &mut aperture) } != 0
            || Span::VA + bytes > aperture
        {
            return Err(-22);
        }
        let table = self
            .alloc_vram(Span::TABLE_BYTES + Span::PAGE, Span::PAGE)
            .ok_or(-12)?;
        let layout = Span::new(table, data, bytes).ok_or(-22)?;
        let instance = table + Span::TABLE_BYTES;
        let pdb = ramin::encode_pdb(
            Some(ramin::RootDescriptor {
                dma_address: table,
                aperture: ramin::Aperture::Video,
                volatile: false,
            }),
            ramin::Target::Base,
            false,
            ramin::BaseFeatures {
                version2: true,
                big_page_64k: true,
            },
        )
        .map_err(|_| -22)?;
        self.pramin_zero_pascal_checked(table, Span::TABLE_BYTES + Span::PAGE)?;
        for (offset, word) in layout.directories() {
            self.pramin_write64(table + offset, word);
        }
        for page in 0..(bytes / Span::PAGE) as u16 {
            let (offset, word) = layout.pte(page).ok_or(-22)?;
            self.pramin_write64(table + offset, word);
        }
        self.pramin_write32(instance + u64::from(pdb.low.offset), pdb.low.value);
        self.pramin_write32(instance + u64::from(pdb.high.offset), pdb.high.value);
        let limit = Span::VA + bytes - 1;
        self.pramin_write64(instance + 0x208, limit);
        let samples = [(0x400, 0x73c1_0001), (bytes - 4, 0x73c1_0002)];
        for (off, value) in samples {
            self.pramin_write32(data + off, value);
        }
        let flushed = self.flush_pascal_bar1();
        let valid = flushed.is_ok()
            && self.pramin_read32_checked(instance + u64::from(pdb.low.offset))
                == Some(pdb.low.value)
            && self.pramin_read32_checked(instance + u64::from(pdb.high.offset))
                == Some(pdb.high.value)
            && self.pramin_read32_checked(instance + 0x208) == Some(limit as u32)
            && self.pramin_read32_checked(instance + 0x20c) == Some((limit >> 32) as u32)
            && self.pascal_bar1_tables_match(&layout, table, bytes)
            && samples
                .iter()
                .all(|&(off, expected)| self.pramin_read32_checked(data + off) == Some(expected));
        unsafe { nv_rs_bringup_note(self.pci, 0x4c47_007a, u32::from(valid)) };
        let mapped = if valid {
            unsafe { nv_rs_pci_bar1_map(self.pci, Span::VA, bytes) }
        } else {
            -5
        };
        if mapped != 0 {
            for (off, _) in samples {
                self.pramin_write32(data + off, 0);
            }
            self.flush_bus();
            return Err(mapped);
        }

        let bind = (1 << 31) | (instance >> 12) as u32;
        let userd = (1 << 28) | (Span::VA >> 12) as u32;
        self.pascal_userd_bar1 = Some(PascalUserdBar1 {
            data,
            bytes,
            previous_block: previous,
            previous_userd,
            programmed_block: bind,
            programmed_userd: userd,
            ready: false,
        });
        let result = (|| {
            self.write_pascal_register(reg, bind)?;
            if !self.wait_pascal_bar1_bind() || self.read_pascal_register(BAR1_BLOCK) != Some(bind)
            {
                return Err(-5);
            }
            let invalidate = self.invalidate_pascal_bar1(table);
            unsafe {
                nv_rs_bringup_note(self.pci, 0x4c47_007b, invalidate.err().unwrap_or(0) as u32)
            };
            invalidate?;
            for (off, expected) in samples {
                let mut value = 0;
                let rc = unsafe { nv_rs_pci_bar1_read32(self.pci, off, &mut value) };
                unsafe { nv_rs_bringup_note(self.pci, 0x4c47_0072, value) };
                if rc != 0 || value != expected {
                    return Err(-5);
                }
                let rc = unsafe { nv_rs_pci_bar1_write32(self.pci, off, !expected) };
                if rc != 0 {
                    return Err(rc);
                }
            }
            self.flush_pascal_bar1()?;
            for (off, expected) in samples {
                let observed = self.pramin_read32_checked(data + off);
                unsafe { nv_rs_bringup_note(self.pci, 0x4c47_0073, observed.unwrap_or(u32::MAX)) };
                if observed != Some(!expected) {
                    return Err(-5);
                }
            }
            Ok(())
        })();
        unsafe { nv_rs_pci_bar1_unmap(self.pci) };
        for (off, _) in samples {
            self.pramin_write32(data + off, 0);
        }
        let flushed = self.flush_pascal_bar1();
        if let Err(error) = result.and(flushed) {
            self.restore_pascal_userd_bar1()?;
            return Err(error);
        }
        if self.write_pascal_register(userd_reg, userd).is_err()
            || self.read_pascal_register(userd_reg as u32) != Some(userd)
        {
            self.restore_pascal_userd_bar1()?;
            return Err(-5);
        }
        if let Some(binding) = &mut self.pascal_userd_bar1 {
            binding.ready = true;
        }
        unsafe { nv_rs_bringup_note(self.pci, 0x4c47_0075, userd) };
        Ok(())
    }

    #[inline(never)]
    fn pascal_bar1_tables_match(
        &self,
        layout: &mmu_v2_pascal::Bar1VramSpan,
        table: u64,
        bytes: u64,
    ) -> bool {
        use mmu_v2_pascal::Bar1VramSpan as Span;

        let matches = |offset, word: u64| {
            self.pramin_read32_checked(table + offset) == Some(word as u32)
                && self.pramin_read32_checked(table + offset + 4) == Some((word >> 32) as u32)
        };
        layout
            .directories()
            .into_iter()
            .all(|(offset, word)| matches(offset, word))
            && (0..(bytes / Span::PAGE) as u16).all(|page| {
                layout
                    .pte(page)
                    .is_some_and(|(offset, word)| matches(offset, word))
            })
    }

    pub(crate) fn has_pascal_userd_bar1(&self) -> bool {
        self.pascal_userd_bar1.is_some()
    }

    fn live_pascal_userd(&self) -> Option<PascalUserdBar1> {
        use nv_rs_core::{fifo::load::BAR1_USERD_BASE, mmu::bar1_setup::BAR1_BLOCK};

        let binding = self.pascal_userd_bar1?;
        (self.active
            && binding.ready
            && self.read_pascal_register(BAR1_BLOCK) == Some(binding.programmed_block)
            && self.read_pascal_register(BAR1_USERD_BASE) == Some(binding.programmed_userd))
        .then_some(binding)
    }

    pub(crate) fn pascal_userd_offset(&self, address: u64, length: u64, block: u32) -> Option<u64> {
        use nv_rs_core::gpu::legacy_hal::mmu_v2_pascal::Bar1VramSpan as Span;

        let binding = self.live_pascal_userd()?;
        let delta = address.checked_sub(binding.data)?;
        let slot_bytes = nv_rs_core::fifo::USERD_BYTES as u64;
        let pool_bytes = u64::from(self.num_channels) * slot_bytes;
        (length != 0
            && delta < pool_bytes
            && delta / Span::PAGE == u64::from(block)
            && length <= slot_bytes - delta % slot_bytes
            && length <= pool_bytes - delta)
            .then_some(Span::VA + delta)
    }

    #[inline(never)]
    fn init_pascal_userd_bar1(&mut self, chip: ChipId) -> Result<(), i32> {
        use nv_rs_core::gpu::mc_load::PMC_ENABLE;
        const PMC_ENABLE_PFIFO: u32 = 1 << 8;
        const PFIFO_INTR: u32 = 0x2100;
        use mmu_v2_pascal::Bar1VramSpan as Span;

        if !matches!(chip, ChipId::Gp100 | ChipId::Gp104) {
            return Ok(());
        }
        let pmc = self.read_pascal_register(PMC_ENABLE).ok_or(-5)?;
        if pmc & PMC_ENABLE_PFIFO == 0 || self.read_pascal_register(PFIFO_INTR).is_none() {
            return Err(-95);
        }
        let bytes = (u64::from(self.num_channels) * nv_rs_core::fifo::USERD_BYTES as u64)
            .next_multiple_of(Span::PAGE);
        if bytes == 0 || bytes > Span::VA {
            return Err(-22);
        }
        let cursor = self.vram_cursor;
        let data = self.alloc_vram(bytes, Span::PAGE).ok_or(-12)?;
        let result = self.bind_pascal_userd_bar1(data, bytes);
        if result.is_err() && self.pascal_userd_bar1.is_none() {
            self.vram_cursor = cursor;
        }
        result
    }

    /// Activates the live engine for a Maxwell (`GM107`–`GM206`) or Pascal (`GP100`–`GP108`)
    /// GPU using `nv_rs_core::gpu::legacy_hal`.
    #[inline(never)]
    pub fn activate_legacy(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        profile: &'static LegacyChipProfile,
        main_ctx_size: u64,
        vram_bytes: u64,
        vram_probed: bool,
        golden: LegacyGolden<'_>,
    ) -> Result<(), i32> {
        self.gpu_id = gpu_id;
        self.pci = pci;
        self.arch_mode = if profile.id.is_maxwell() {
            EngineArchMode::Maxwell(profile.id)
        } else {
            EngineArchMode::Pascal(profile.id)
        };
        self.num_channels = profile.max_channels;
        let (cursor, floor, _video_last) = nv_rs_core::mmu::vram::legacy_vram_window(vram_bytes);
        self.vram_floor = floor;
        self.vram_cursor = cursor;
        if vram_probed {
            if let Err(error) = self.init_pascal_userd_bar1(profile.id) {
                unsafe { nv_rs_bringup_note(pci, 0x4c47_0074, error as u32) };
                // On an uncertain rollback, abort before publishing the engine.
                if self.has_pascal_userd_bar1() {
                    let _ = self.restore_pascal_userd_bar1();
                    self.pci = core::ptr::null_mut();
                    if self.pascal_userd_bar1.is_none() {
                        self.gpu_id = 0;
                    }
                    return Err(error);
                }
            }
        }
        self.clear_vram_free();
        // GM20x with maxwell_wpr: allocate below this GPU's WPR region and PMU memory,
        // which must lie inside the internal window (never in the user heap).
        // A WPR block below the internal window (the bottom first fit) reserves nothing: the
        // arena keeps its own floor above it. Only a block inside the window caps the arena.
        if let Some(at) = crate::maxwell_wpr::vram_ceiling(pci) {
            if at > self.vram_floor {
                self.vram_cursor = self.vram_cursor.min(at);
            }
        }
        self.reset_mig_and_pmu_defaults(true);
        self.used_runlists = 0;
        self.tracked_tsgs.clear_and_free();
        self.tracked_channels.clear_and_free();
        if let Some(dummy) = self.alloc_vram(0x1000, 0x1000) {
            self.pramin_zero(dummy, 0x1000);
            self.dummy_page = dummy;
        }
        for rl in 0..MAX_RUNLISTS {
            for b in 0..2 {
                if let Some(addr) = self.alloc_vram(RUNLIST_BYTES, 0x1000) {
                    self.runlist_bufs[rl][b] = addr;
                }
            }
            self.runlist_flip[rl] = 0;
            self.runlist_pending[rl] = [false; 2];
        }
        let main_sz = if main_ctx_size != 0 {
            main_ctx_size
        } else {
            0x18_0000
        };
        self.gr_ctx_sizes[0] = ContextBuffer {
            size: main_sz,
            alignment: 0x1000,
        };
        self.gr_ctx_sizes[1] = ContextBuffer {
            size: 0x1000,
            alignment: 0x1000,
        };
        self.gr_ctx_count = 2;
        let ctx_vram = self.alloc_vram(main_sz, 0x1000);
        if let Some(ctx_vram) = ctx_vram {
            self.pramin_zero(ctx_vram, main_sz);
            self.gr_ctx_vram = ctx_vram;
        }
        // Fail closed: GM200 is exposed only with a FECS-saved golden image. A failed
        // creation (no netlist, no context, GR refused) is returned to the caller, which
        // then neither parks nor signals readiness, so a later open retries the bring-up.
        if let LegacyGolden::Gm200(feed) = golden {
            let lists = feed.map(|f| f.lists);
            let fecs = feed.map(|f| f.fecs);
            if !self.create_golden_gm200(ctx_vram, main_sz, lists, fecs) {
                self.deactivate();
                return Err(-5);
            }
        }
        self.active = true;
        Ok(())
    }

    /// `golden_run_gm200::run` with the outcome in the bring-up notes (step 0 when a
    /// check refused before GR was touched, status 0x56 without netlist or context).
    #[inline(never)]
    fn create_golden_gm200(
        &mut self,
        ctx_vram: Option<u64>,
        ctx_bytes: u64,
        lists: Option<nv_rs_core::gpu::golden_run_gm200::Lists<'_>>,
        fecs: Option<nv_rs_core::gpu::gr_images::Engine<'_>>,
    ) -> bool {
        let pci = self.pci;
        let mut memory = nv_rs_core::gpu::golden_channel_gm200::Backings::default();
        let out = match (ctx_vram, lists, fecs) {
            (Some(ctx), Some(lists), Some(fecs)) => {
                let mut out = nv_rs_core::gpu::golden_run_gm200::run(
                    self,
                    ctx,
                    ctx_bytes,
                    &lists,
                    &fecs,
                    &mut memory,
                );
                if out.status == NvStatus::OK && !self.legacy_runtime_ctx_setup(&memory) {
                    out.status = NvStatus::INSUFFICIENT_RESOURCES;
                    out.step = NOTE_STEP_RUNTIME_SETUP;
                }
                // Bring-up probe: stash the aliased compute method-init list
                // (0xb197 -> 0xb1c0 per entry) for the poll-path live replay.
                if out.status == NvStatus::OK {
                    // Bring-up note: stash reached (0x4d58_0bd2 = entry count).
                    let dst = unsafe { &mut *ptr::addr_of_mut!(ALIAS_LIST) };
                    let mut n = 0usize;
                    for chunk in lists.sw_method_init.as_chunks::<8>().0 {
                        let addr = u32::from_le_bytes([
                            chunk[0], chunk[1], chunk[2], chunk[3],
                        ]);
                        if addr as u16 != 0xb197 || n + 8 > dst.len() {
                            continue;
                        }
                        let hi = addr & 0xffff_0000;
                        let aliased = hi | 0xb1c0;
                        let data = [
                            chunk[4], chunk[5], chunk[6], chunk[7],
                        ];
                        dst[n..n + 4].copy_from_slice(&aliased.to_le_bytes());
                        dst[n + 4..n + 8].copy_from_slice(&data);
                        n += 8;
                    }
                    ALIAS_LEN.store(n as u32, Ordering::Relaxed);
                    unsafe {
                        nv_rs_bringup_note(pci, 0x4d58_0bd2, n as u32);
                    }
                    {
                        let ndst = unsafe { &mut *ptr::addr_of_mut!(NATIVE_LIST) };
                        let take = (lists.sw_method_init.len().min(ndst.len())) & !3;
                        let mut off = 0usize;
                        while off < take {
                            let w = u32::from_le_bytes(
                                lists.sw_method_init[off..off + 4].try_into().unwrap(),
                            );
                            ndst[off..off + 4].copy_from_slice(&w.to_le_bytes());
                            off += 4;
                        }
                        NATIVE_LEN.store(take as u32, Ordering::Relaxed);
                    }
                } else {
                    unsafe {
                        nv_rs_bringup_note(pci, 0x4d58_0bd3, out.status.0);
                    }
                }
                out
            }
            _ => nv_rs_core::gpu::gr_golden::GoldenOutcome {
                status: NvStatus::NOT_SUPPORTED,
                step: nv_rs_core::gpu::golden_run_gm200::STEP_PREPARE,
                fecs_mailbox0: 0,
                gr_status: 0,
            },
        };
        self.flush_bus();
        unsafe {
            nv_rs_bringup_note(pci, NOTE_GOLDEN, out.status.0);
            nv_rs_bringup_note(pci, NOTE_GOLDEN_STEP, out.step);
            nv_rs_bringup_note(pci, NOTE_GOLDEN_MB0, out.fecs_mailbox0);
            nv_rs_bringup_note(pci, NOTE_GOLDEN_STAT, out.gr_status);
            // GR intr, exception status, FE/class error code, activity pending,
            // FECS host intr after the creation (0x474f0005..9).
            for (i, reg) in [0x40_0100u32, 0x40_0108, 0x40_0110, 0x40_060c, 0x40_9c18]
                .into_iter()
                .enumerate()
            {
                let value = nv_rs_core::gpu::gr_golden::Io::read32(self, reg);
                nv_rs_bringup_note(pci, NOTE_GOLDEN_STAT + 1 + i as u32, value);
            }
            // Post-load falcon state (0x474f0010..7): FECS CPUCTL, MAILBOX0/1,
            // the IMEM capacity word, HWCFG, the falcon2 reset register, and
            // the GPCCS CPUCTL/alias. Decodes whether the direct load started
            // the CPU or left it held in reset.
            for (i, reg) in [
                nv_rs_core::gpu::gr_fecs_direct::FECS_CPUCTL,
                0x40_9800,
                0x40_9804,
                nv_rs_core::gpu::gr_fecs_direct::FECS_IMEM_CAPACITY,
                0x40_9108,
                nv_rs_core::gpu::gr_fecs_direct::FECS2_RESET,
                nv_rs_core::gpu::gr_fecs_direct::GPCCS_CPUCTL,
                nv_rs_core::gpu::gr_fecs_direct::GPCCS_CPUCTL_ALIAS,
            ]
            .into_iter()
            .enumerate()
            {
                let value = nv_rs_core::gpu::gr_golden::Io::read32(self, reg);
                nv_rs_bringup_note(pci, 0x474f_0010 + i as u32, value);
            }
            nv_rs_bringup_note(
                pci,
                0x474f_000a,
                nv_rs_core::gpu::golden_create_gm200::GO_IDLE_MISS
                    .load(core::sync::atomic::Ordering::Relaxed),
            );
            // First busy bundle and activity then (0x474f0040..47).
            for (i, slot) in nv_rs_core::gpu::gr_golden::FIRST_BUSY.iter().enumerate() {
                nv_rs_bringup_note(
                    pci,
                    0x474f_0040 + i as u32,
                    slot.load(core::sync::atomic::Ordering::Relaxed),
                );
            }
            // Probe (2026-12-22): bundle-CB regs after creation + template scan.
            // 0x4d58_0be0..3 = 0x408004/0x408008/0x418e24/0x418e28 post-create;
            // 0x4d58_0be4 = first offset in template of word 0x80000030 (bundle
            // CB size word), 0x4d58_0be5 = its count, 0x4d58_0be6 = ctx_bytes.
            for (i, reg) in [0x40_8004u32, 0x40_8008, 0x41_8e24, 0x41_8e28]
                .into_iter()
                .enumerate()
            {
                let value = nv_rs_core::gpu::gr_golden::Io::read32(self, reg);
                nv_rs_bringup_note(pci, 0x4d58_0be0 + i as u32, value);
            }
            // Probe 4: FE ctxsw user-state in the working post-create state.
            nv_rs_bringup_note(
                pci,
                0x4d58_0bf9,
                nv_rs_core::gpu::gr_golden::Io::read32(
                    self,
                    nv_rs_core::gpu::gr_golden::FE_CTXSW_USER_STATE,
                ),
            );
            if let Some(ctx) = ctx_vram {
                let mut first = 0xffff_ffffu32;
                let mut count = 0u32;
                let mut off = 0u64;
                while off + 4 <= ctx_bytes {
                    if self.pramin_read32(ctx + off) == 0x8000_0030 {
                        if first == 0xffff_ffff {
                            first = off as u32;
                        }
                        count += 1;
                    }
                    off += 4;
                }
                nv_rs_bringup_note(pci, 0x4d58_0be4, first);
                nv_rs_bringup_note(pci, 0x4d58_0be5, count);
                nv_rs_bringup_note(pci, 0x4d58_0be6, ctx_bytes as u32);
            }
            // GR activity before (0x474f0020..2f) and after (0x474f0030..3f) the bundles.
            for (row, base) in [0x474f_0020u32, 0x474f_0030].into_iter().enumerate() {
                for (i, slot) in nv_rs_core::gpu::golden_create_gm200::SNAPSHOT[row]
                    .iter()
                    .enumerate()
                {
                    nv_rs_bringup_note(
                        pci,
                        base + i as u32,
                        slot.load(core::sync::atomic::Ordering::Relaxed),
                    );
                }
            }
        }
        // The test channel is diagnostic, but a channel PFIFO may still reference
        // keeps the runtime inactive.
        out.status == NvStatus::OK && self.run_test_channel_gm200(&memory)
    }

    /// `test_channel_gm200::run` on the last channel ID, reported in notes 0x4348_0001..8
    /// (status, step, GR semaphore, host semaphore, CCSR, PFIFO intr, GR intr, GR status),
    /// then 0x4348_0009..11 (`FIFO_REGS` values and the CCSR instance word),
    /// then 0x4348_0012..14 (0x1704 and 0x2254 before the run, GP_PUT read back),
    /// and through `Report` 0x4348_0015 + index: `ERR_REGS` 0x15..0x26, golden header
    /// words before the rewrite 0x27..0x2f, `ENTRY_REGS` at entry 0x30..0x33.
    /// Diagnostic only, except that it returns false when the channel's retirement was
    /// not confirmed (the engine then stays inactive).
    #[inline(never)]
    fn run_test_channel_gm200(
        &mut self,
        golden: &nv_rs_core::gpu::golden_channel_gm200::Backings,
    ) -> bool {
        let pci = self.pci;
        let chid = self.num_channels.saturating_sub(1).min(0xfff);
        // Bring-up probe order (Dec 22, round 2): GRAPHICS first (with the libcuda
        // countdown both classes share now) — the 15:42 graphics-as-second run
        // hit the unrelated 0x56/step-0 second-run failure before executing PB,
        // so discriminate on a virgin FE: graphics+countdown71 vs compute.
        // Report offset 0x800 keeps the compute run's ERR/FAIL/MARK block separate
        // from the graphics run's (both write NOTE+0x14+idx).
        let pb_variant = unsafe { nv_rs_test_pb_variant() };
        // Probe43: smoke-only discriminator (test_skip=1): if libcuda then
        // progresses past SET_OBJECT, the test-channel runs (load/preempt)
        // were the interference. Retired=true keeps activation semantics.
        if unsafe { nv_rs_test_skip() } != 0 {
            unsafe { nv_rs_bringup_note(pci, NOTE_TEST_CHANNEL + 0x1300, 0x5150) };
            return true;
        }
        let compute_first = unsafe { nv_rs_test_compute_first() } != 0;
        unsafe {
            nv_rs_bringup_note(
                pci,
                NOTE_TEST_CHANNEL + 0x1300,
                pb_variant | (u32::from(compute_first) << 8),
            );
        }
        let alias_len = ALIAS_LEN.load(Ordering::Relaxed) as usize;
        let alias_slice = if alias_len > 0 && alias_len <= 0x2b00 {
            // SAFETY: stashed at golden creation, single writer, read here.
            unsafe {
                core::slice::from_raw_parts(
                    core::ptr::addr_of!(ALIAS_LIST).cast::<u8>(),
                    alias_len,
                )
            }
        } else {
            &[][..]
        };
        let native_len = NATIVE_LEN.load(Ordering::Relaxed) as usize;
        let native_slice = if native_len > 0 && native_len <= 0x2b00 {
            // SAFETY: module-lifetime static, single-writer at creation.
            unsafe {
                core::slice::from_raw_parts(
                    core::ptr::addr_of!(NATIVE_LIST).cast::<u8>(),
                    native_len,
                )
            }
        } else {
            &[][..]
        };
        // Probe23b: test_compute_first runs the compute class on the virgin FE
        // (report offset 0; graphics second at offset 0x800) — the second run
        // historically dies step-0/0x56 before executing its PB. Outcome word
        // bases are unchanged (compute NOTE+0x1000, graphics NOTE+0); only the
        // Report blocks move (first run at offset 0, second at 0x800).
        let (out, compute) = if compute_first {
            TEST_REPORT_OFFSET.store(0, Ordering::Relaxed);
            let compute = nv_rs_core::gpu::test_channel_gm200::run_class(
                self,
                chid,
                golden,
                0xb1c0,
                alias_slice,
                pb_variant,
            );
            self.flush_bus();
            TEST_REPORT_OFFSET.store(0x800, Ordering::Relaxed);
            let out = nv_rs_core::gpu::test_channel_gm200::run(self, chid, golden, pb_variant, native_slice);
            self.flush_bus();
            TEST_REPORT_OFFSET.store(0, Ordering::Relaxed);
            (out, compute)
        } else {
            TEST_REPORT_OFFSET.store(0, Ordering::Relaxed);
            let out = nv_rs_core::gpu::test_channel_gm200::run(self, chid, golden, pb_variant, native_slice);
            self.flush_bus();
            TEST_REPORT_OFFSET.store(0x800, Ordering::Relaxed);
            let compute = nv_rs_core::gpu::test_channel_gm200::run_class(
                self,
                chid,
                golden,
                0xb1c0,
                alias_slice,
                pb_variant,
            );
            self.flush_bus();
            TEST_REPORT_OFFSET.store(0, Ordering::Relaxed);
            (out, compute)
        };
        let compute_words = [
            compute.status.0,
            compute.step,
            compute.gr_sem,
            compute.host_sem,
            compute.ccsr,
            compute.pfifo_intr,
            compute.gr_intr,
            compute.gr_status,
        ];
        for (i, &w) in compute_words
            .iter()
            .chain(compute.fifo.iter())
            .chain(compute.bar1.iter())
            .enumerate()
        {
            unsafe { nv_rs_bringup_note(pci, NOTE_TEST_CHANNEL + 0x1000 + i as u32, w) };
        }

        // Bring-up probe: FECS ctxsw state right after the compute-class run —
        // the ctxsw log (0x409c18) should name the failure (graphics.md:427).
        for (i, reg) in [
            0x40_9c18u32,
            0x40_9c24,
            0x40_9c20,
            0x40_4170,
            0x40_060c,
            0x40_0700,
            0x40_4154,
            0x41_a018,
            // FE method-addr latch: did the FE get past the compute class root?
            0x40_4488,
            0x40_448c,
            // FECS current instance (bit31 = instance loaded; REA expected after load).
            0x40_9b00,
        ]
        .into_iter()
        .enumerate()
        {
            let value = nv_rs_core::gpu::gr_golden::Io::read32(self, reg);
            unsafe { nv_rs_bringup_note(pci, NOTE_TEST_CHANNEL + 0x1200 + i as u32, value) };
        }
        let words = [
            out.status.0,
            out.step,
            out.gr_sem,
            out.host_sem,
            out.ccsr,
            out.pfifo_intr,
            out.gr_intr,
            out.gr_status,
        ];
        for (i, &w) in words
            .iter()
            .chain(out.fifo.iter())
            .chain(out.bar1.iter())
            .enumerate()
        {
            unsafe { nv_rs_bringup_note(pci, NOTE_TEST_CHANNEL + i as u32, w) };
        }
        out.retired
    }

    /// Configures MIG hardware capability based on GPU architecture family:
    /// Ampere (`GA100`+), Hopper (`GH100`), Blackwell (`GB100`+) support MIG;
    /// Volta (`GV100`), Maxwell, Pascal remain hardware-faithfully disabled.
    #[allow(dead_code)]
    pub fn configure_mig_for_arch(&mut self, family: ArchFamily) {
        let supported = matches!(
            family,
            ArchFamily::Ampere
                | ArchFamily::Hopper
                | ArchFamily::Blackwell1
                | ArchFamily::Blackwell2
                | ArchFamily::Rubin
        );
        self.mig_mgr.hw_supported = supported;
        self.mig_mgr.static_info_ready = supported;
    }

    #[allow(dead_code)]
    pub fn mig_set_mode(&mut self, enable: bool) -> NvStatus {
        match self.mig_mgr.set_mig_mode(enable) {
            Ok(()) => NvStatus::OK,
            Err(code) => NvStatus(code),
        }
    }

    #[allow(dead_code)]
    pub fn mig_create_gpu_instance(
        &mut self,
        swizzle_id: u32,
        profile: MigGiProfile,
    ) -> Result<MigGpuInstance, NvStatus> {
        self.mig_mgr
            .create_gpu_instance(swizzle_id, profile)
            .map_err(NvStatus)
    }

    #[allow(dead_code)]
    pub fn mig_create_compute_instance(
        &mut self,
        gi_swizzle_id: u32,
        gpc_count: u8,
    ) -> Result<MigComputeInstance, NvStatus> {
        self.mig_mgr
            .create_compute_instance(gi_swizzle_id, gpc_count)
            .map_err(NvStatus)
    }

    #[allow(dead_code)]
    pub fn mig_get_partition(&self, swizzle_id: u32) -> Result<MigGpuInstance, NvStatus> {
        self.mig_mgr
            .get_partition_by_swizzle_id(swizzle_id)
            .map_err(NvStatus)
    }

    /// Dynamic PMU thermal/fan/power/P-state control loop tick:
    /// reads `NV_THERM_TEMP1_SENSOR_TSENSE(0)` (`0x20460`), evaluates `ThermalPolicyState`,
    /// updates `FanPolicyState` PWM curve, and steps `ClockPerfTable` P-state when throttling.
    #[inline(never)]
    pub fn pmu_control_tick(&mut self) -> (NvTemp, ThermalThrottleLevel, u8) {
        let raw = self.rd32(u64::from(NV_THERM_TEMP1_SENSOR_TSENSE_BASE));
        let temp = if (raw & 0x6000_0000) != 0 {
            NvTemp::from_tsense_raw(raw)
        } else {
            NvTemp::from_celsius(45)
        };
        let level = self.thermal_policy.evaluate(temp);
        self.last_throttle = level;
        let pct = self.fan_policy.curve_pct(
            temp,
            NvTemp::from_celsius(40),
            self.thermal_policy.target_temp,
        );
        self.fan_policy.current_pct = pct;
        let target_pstate = match level {
            ThermalThrottleLevel::Nominal => 0,
            ThermalThrottleLevel::AcousticCap | ThermalThrottleLevel::HardwareSlowdown => 2,
            ThermalThrottleLevel::EmergencyShutdown => 8,
        };
        let _ = self.clock_perf.set_pstate(target_pstate);
        (temp, level, pct)
    }

    /// `_nv058605rm` (`0x20802609`): serialize 0x38-byte power policy status.
    #[inline(never)]
    pub fn pmu_get_power_status(&self, out: &mut [u8; 0x38]) -> NvStatus {
        match self.power_policy.serialize_status_0x38(out) {
            Ok(()) => NvStatus::OK,
            Err(code) => NvStatus(code),
        }
    }

    /// `_nv058606rm` (`0x20802620`): apply 0x38-byte power policy control and latch 16B PMU RPC.
    #[inline(never)]
    pub fn pmu_apply_power_control(&mut self, inp: &[u8; 0x38]) -> NvStatus {
        match self.power_policy.apply_control_0x38(inp) {
            Ok(rpc) => {
                self.last_pmu_rpc = rpc;
                NvStatus::OK
            }
            Err(code) => NvStatus(code),
        }
    }

    /// `_nv058570rm` (`0x20802608`): return fan cooler control mode (`0=Auto, 1=Manual, 2=Unsupported`).
    pub const fn pmu_get_fan_mode(&self) -> u8 {
        self.fan_policy.mode as u8
    }

    /// `_nv058684rm` (`0x20802607`): validate single clock domain bit.
    pub const fn pmu_validate_clock_domain(&self, domain_bit: u32) -> NvStatus {
        match self.clock_perf.validate_single_domain(domain_bit) {
            Ok(()) => NvStatus::OK,
            Err(code) => NvStatus(code),
        }
    }

    /// `_nv058506rm` (`0x20802069`): read perf counter by index (`0..5`).
    #[allow(dead_code)]
    pub const fn pmu_get_perf_counter(&self, index: u32) -> Result<u32, NvStatus> {
        match self.clock_perf.get_perf_counter(index) {
            Ok(v) => Ok(v),
            Err(code) => Err(NvStatus(code)),
        }
    }

    /// Clears GV100 PGRAPH HWW / SM warp+global exception status registers matching
    /// 580.178.04 (`_nv032269rm` + `_nv032291rm`) so `NV_PGRAPH_INTR` bit 21 (`0x200000`)
    /// deasserts and FECS can preempt the faulting TSG cleanly.
    #[inline(never)]
    pub fn rc_clear_pgraph_exceptions(&mut self) {
        if !self.active || self.pci.is_null() {
            return;
        }
        // Clear FE / MEMFMT / SKED HWW ESRs (bit 30 = RESET, `_nv032269rm`).
        for reg in [0x40_4000u64, 0x40_4600, 0x40_4490] {
            let v = self.rd32(reg);
            self.wr32(reg, v | 0x4000_0000);
        }
        // Broadcast TPC (`0x419800`): GV100 SM0/SM1 HWW warp & global ESRs (`_nv032291rm`).
        // SM0/SM1 HWW_WARP_ESR (`+0x730` / `+0x7b0`) = 0;
        // SM0/SM1 HWW_GLOBAL_ESR (`+0x734` / `+0x7b4`) = W1C;
        // TPC SM_HWW_GLOBAL_ESR (`+0x614`) = W1C.
        self.wr32(0x41_9f30, 0);
        self.wr32(0x41_9fb0, 0);
        self.wr32(0x41_9f34, 0xffff_ffff);
        self.wr32(0x41_9fb4, 0xffff_ffff);
        self.wr32(0x41_9e14, 0xffff_ffff);
        // Broadcast GPC HWW ESRs (`_nv032269rm` / `_nv032296rm` / `_nv032287rm`).
        for reg in [0x41_8900u64, 0x41_8824, 0x41_9028] {
            let v = self.rd32(reg);
            if v != u32::MAX {
                self.wr32(reg, v | 0x4000_0000);
            }
        }
        // Acknowledge PGRAPH_INTR and ensure PGRAPH_FIFO is enabled.
        for _ in 0..16 {
            let gr_intr = self.rd32(0x40_0100);
            if gr_intr == 0 || gr_intr == u32::MAX {
                break;
            }
            self.wr32(0x40_0100, gr_intr);
            let ctl = self.rd32(0x40_0500);
            if ctl != u32::MAX && (ctl & 1) == 0 {
                self.wr32(0x40_0500, ctl | 1);
            }
        }
        self.flush_bus();
    }

    /// Clears post-fault HUB/PFIFO/PGRAPH exception interrupts, resets stuck PGRAPH ctxsw
    /// state, preempts `runlist`, and drains PGRAPH back to idle.
    /// Returns `(gr_status_0x400700, fecs_ctx_0x409b00, eng_status_0x2640)`.
    #[inline(never)]
    pub fn rc_clear_engine_faults(&mut self, runlist: u32) -> (u32, u32, u32) {
        if !self.active || self.pci.is_null() {
            return (0, 0, 0);
        }
        let rl_bit = 1u32 << (runlist & 31);
        // 1. Disable scheduling on the faulting runlist (`0x2630`).
        let sched = self.rd32(SCHED_DISABLE_REG);
        if sched == u32::MAX {
            return (u32::MAX, u32::MAX, u32::MAX);
        }
        self.wr32(SCHED_DISABLE_REG, sched | rl_bit);

        // 2. Cancel any remaining stalled replayable faults if HUB fault bit (bit 9) is asserted,
        //    and clear `NV_PFB_PRI_MMU_FAULT_STATUS` (`0x100e60` bit 31 = VALID_CLEAR).
        let pmc0 = self.rd32(0x100);
        if pmc0 != u32::MAX && (pmc0 & 0x200) != 0 {
            for _ in 0..10_000 {
                let v = self.rd32(0x10_0c80);
                if v == u32::MAX || (v & 0x00ff_0000) != 0 {
                    break;
                }
            }
            self.wr32(0x10_0cb8, 0);
            self.wr32(0x10_0cec, 0);
            // TRIGGER | ALL_VA | ALL_PDB | REPLAY_CANCEL_GLOBAL (4<<3) | SYS_MEMBAR | ACK_GLOBALLY
            self.wr32(0x10_0cbc, 0x8000_00e3);
            for _ in 0..10_000 {
                let v = self.rd32(0x10_0c80);
                if v == u32::MAX || (v & 0x8000) != 0 {
                    break;
                }
            }
        }
        let fstat = self.rd32(0x10_0e60);
        if fstat != 0 && fstat != u32::MAX {
            self.wr32(0x10_0e60, 0x8000_0000);
        }
        self.rc_clear_pgraph_exceptions();

        // 3. Isolate the faulted engine in PFIFO (`_nv028316rm` -> `_nv028297rm`):
        //    mask `NV_PFIFO_INTR_EN_0` bit 28 (`0x2140`), trigger `0x2a30 + eng*4 = 0x100`,
        //    poll & W1C `0x259c`, then restore `0x2140`.
        let eng_reg = 0x2a30u64 + u64::from(runlist & 31) * 4;
        let saved_intr_en = self.rd32(0x2140);
        if saved_intr_en == u32::MAX {
            let cur_sched = self.rd32(SCHED_DISABLE_REG);
            if cur_sched != u32::MAX {
                self.wr32(SCHED_DISABLE_REG, cur_sched & !rl_bit);
            }
            return (u32::MAX, u32::MAX, u32::MAX);
        }
        self.wr32(0x2140, saved_intr_en & 0xefff_ffff);
        self.wr32(eng_reg, 0x100);
        for _ in 0..10_000 {
            let fault_id = self.rd32(0x259c);
            if fault_id == u32::MAX {
                break;
            }
            if fault_id != 0 {
                self.wr32(0x259c, fault_id);
                break;
            }
            unsafe { nv_rs_os_busy_us(1) };
        }
        self.wr32(0x2140, saved_intr_en);

        // 4. Exact 580.178.04 `_nv033167rm` (`grHaltAndReset`): if PGRAPH is still busy
        //    or stuck on a faulted context, reset GR0 via `NV_PMC_ENABLE` bit 12 + re-run
        //    GR StateLoad (`_nv033298rm`) + PMU ACR FECS/GPCCS bootstrap (`_nv033633rm`)
        //    on the live runtime bring-up thread. Fall back to FECS ctxsw pulse if runtime
        //    reset is unavailable.
        if self.rd32(0x40_0700) != 0
            || (self.rd32(0x40_9b00) & 0x8000_0000) != 0
            || (self.rd32(0x2640) & 0x8000_0000) != 0
        {
            let reset_rc = unsafe { nv_rs_runtime_request_gr_reset(self.pci) };
            if reset_rc != 0 {
                for clk_reg in [0x40_988cu64, 0x41_a88c, 0x40_8a14] {
                    let v = self.rd32(clk_reg);
                    self.wr32(clk_reg, v | 0x10);
                    let _ = self.rd32(clk_reg);
                }
                self.wr32(0x40_9614, 0x70);
                unsafe { nv_rs_os_busy_us(10) };
                let _ = self.rd32(0x40_9614);
                self.wr32(0x40_9614, 0x770);
                unsafe { nv_rs_os_busy_us(10) };
                let _ = self.rd32(0x40_9614);
                for clk_reg in [0x40_988cu64, 0x41_a88c, 0x40_8a14] {
                    let v = self.rd32(clk_reg);
                    self.wr32(clk_reg, v & !0x10);
                    let _ = self.rd32(clk_reg);
                }
            }
            let cur_ctx = self.rd32(0x40_9b00);
            self.wr32(0x40_9b00, cur_ctx & 0x7fff_ffff);
            self.rc_clear_pgraph_exceptions();
        }

        // 5. Clear PFIFO engine fault state (`_nv028142rm`: `0x2a30 + eng*4 = 0`;
        //    `_nv028126rm` / `_nv028124rm`: `0x262c = 1 << runlist`), clear
        //    `NV_PFB_PRI_MMU_FAULT_STATUS` (`0x100e60`), and invalidate MMU TLB.
        self.wr32(eng_reg, 0);
        self.wr32(0x262c, rl_bit);
        if self.rd32(0x10_0e60) != 0 {
            self.wr32(0x10_0e60, 0x8000_0000);
        }
        self.wr32(MMU_INVALIDATE_PDB_REG, 0);
        self.wr32(MMU_INVALIDATE_UPPER_REG, 0);
        // Global HUB + GPC TLB invalidate + REPLAY_START_ACK_ALL so replayable faults
        // are un-cancelled and all TLB entries are flushed.
        self.wr32(MMU_INVALIDATE_REG, 0x8000_00d3);
        for _ in 0..10_000 {
            let v = self.rd32(MMU_INVALIDATE_REG);
            if v == u32::MAX || v & 0x8000_0000 == 0 {
                break;
            }
        }
        self.wr32(MMU_INVALIDATE_REG, 0x8000_00c3);
        for _ in 0..10_000 {
            let v = self.rd32(MMU_INVALIDATE_REG);
            if v == u32::MAX || v & 0x8000_0000 == 0 {
                break;
            }
        }
        self.flush_bus();
        self.arm_pgraph_irq();

        // 6. Preempt the runlist (`0x2638`) and re-enable scheduling (`0x2630`).
        self.wr32(RUNLIST_PREEMPT_REG, rl_bit);
        for _ in 0..50_000 {
            let v = self.rd32(RUNLIST_PREEMPT_REG);
            if v == u32::MAX || (v & rl_bit) == 0 {
                break;
            }
            unsafe { nv_rs_os_busy_us(1) };
        }
        let sched = self.rd32(SCHED_DISABLE_REG);
        if sched != u32::MAX {
            self.wr32(SCHED_DISABLE_REG, sched & !rl_bit);
        }

        // 5. Acknowledge PFIFO runlist and top-level PFIFO interrupts.
        let rl_evt = self.rd32(0x2a00);
        if rl_evt != 0 && rl_evt != u32::MAX {
            self.wr32(0x2a00, rl_evt);
        }
        let fifo = self.rd32(0x2100);
        if fifo != u32::MAX {
            if (fifo & 1) != 0 {
                let _ = self.rd32(0x252c);
            }
            let fifo_w1c = fifo & !0x4000_0000;
            if fifo_w1c != 0 {
                self.wr32(0x2100, fifo_w1c);
            }
        }
        self.flush_bus();
        let _ = nv_rs_core::gpu::gr_golden::wait_gr_idle(self);
        (
            self.rd32(0x40_0700),
            self.rd32(0x40_9b00),
            self.rd32(0x2640),
        )
    }

    /// Services pending PFIFO runlist events (`0x2a00`, `_nv028258rm`) and PGRAPH
    /// interrupts/SW methods (`0x400100`, `_nv032696rm` -> `_nv031677rm`:
    /// `0x023c` `_nv033593rm`, `0x0238` `_nv033606rm`, `0x0250` `_nv033585rm`).
    #[inline(never)]
    pub fn service_interrupts(&mut self) {
        if !self.active || self.pci.is_null() {
            return;
        }
        // Diagnostics for the SERVICE_INTERRUPTS poll loop: what is pending when libcuda
        // asks us to service, and whether a runlist submit was ever performed.
        {
            static POLLS: AtomicU32 = AtomicU32::new(0);
            let poll = POLLS.fetch_add(1, Ordering::Relaxed);
            if poll < 8 || poll % 5 == 0 {
                self.note(0x4d58_0094, poll);
                self.note(0x4d58_0095, self.rd32(0x2100));
                self.note(0x4d58_0096, self.rd32(0x2a00));
                self.note(0x4d58_0097, self.rd32(0x40_0100));
                // Bring-up probe: GR FIFO access (0x400500) — the golden path sets
                // 0x10001; without bit 0 the FE never drains a pushbuffer.
                let fifo_ctl = self.rd32(0x40_0500);
                self.note(0x4d58_00ad, fifo_ctl);
                if fifo_ctl != u32::MAX && (fifo_ctl & 1) == 0 {
                    self.wr32(0x40_0500, fifo_ctl | 0x1_0001);
                }
                self.note(0x4d58_0098, self.rd32(RUNLIST_SUBMIT_REG));
                self.note(0x4d58_0099, self.rd32(RUNLIST_BASE_REG));
                self.note(0x4d58_009a, self.rd32(0x100));
                self.note(0x4d58_009b, self.rd32(0x140));
                // Per-runlist engine status (`NV_PFIFO_ENG_RUNLIST(rl)`, bit 20 = PENDING) and
                // the first four entries of the runlist PFIFO was last pointed at.
                for rl in 0..8u32 {
                    self.note(0x4d58_00a0 + rl, self.rd32(0x2284 + 8 * u64::from(rl)));
                }
                let base = u64::from(self.rd32(RUNLIST_BASE_REG)) << 12;
                for e in 0..4u64 {
                    let words = self.vram_read64(base + 8 * e).unwrap_or(u64::MAX);
                    self.note(0x4d58_00a8 + 2 * e as u32, words as u32);
                    self.note(0x4d58_00a9 + 2 * e as u32, (words >> 32) as u32);
                }
                // Channel 0 (libcuda's first): CCSR state, instance block, USERD GP_PUT/GET.
                let ccsr = self.rd32(CCSR_BASE + 4);
                let bind = self.rd32(CCSR_BASE);
                self.note(0x4d58_00b6, ccsr);
                self.note(0x4d58_00b7, bind);
                if bind & 0x8000_0000 != 0 {
                    let inst = u64::from(bind & 0x0fff_ffff) << 12;
                    self.note(0x4d58_00b8, self.pramin_read32(inst + 0x08));
                    self.note(0x4d58_00b9, self.pramin_read32(inst + 0x48));
                    self.note(0x4d58_00ba, self.pramin_read32(inst + 0x4c));
                    let userd = u64::from(self.pramin_read32(inst + 0x08) & !0x3);
                    self.note(0x4d58_00bb, self.pramin_read32(userd + 0x8c));
                    self.note(0x4d58_00bc, self.pramin_read32(userd + 0x88));
                    // Bring-up probe: USERD page contents (notification/completion words).
                    for wi in 0..32u64 {
                        self.note(0x4d58_0800 + wi as u32, self.pramin_read32(userd + 4 * wi));
                    }
                    // Bring-up probe: live GR context header (patch VA/count words).
                    if let Some(slot) = self.tsg_gr_ctxs.iter().find(|s| s.active) {
                        self.note(0x4d58_084f, (slot.vram >> 12) as u32);
                        for (i, off) in [0x10u64, 0x14, 0x18, 0x1c, 0x20, 0x28, 0x2c, 0xf4, 0xf8]
                            .iter()
                            .enumerate()
                        {
                            self.note(
                                0x4d58_0850 + i as u32,
                                self.pramin_read32(slot.vram + off),
                            );
                        }
                        self.note(0x4d58_0859, self.legacy_patch.1);
                        self.note(0x4d58_085a, (self.legacy_patch.0 >> 12) as u32);
                        // Bring-up probe: template header words + main ctx size.
                        for (i, off) in [0x10u64, 0x14, 0x18, 0x1c].iter().enumerate() {
                            self.note(
                                0x4d58_08a0 + i as u32,
                                self.pramin_read32(self.gr_ctx_vram + off),
                            );
                        }
                        self.note(0x4d58_08b0, self.gr_ctx_sizes[0].size as u32);
                        self.note(0x4d58_08b1, (self.gr_ctx_vram >> 12) as u32);
                        // Bring-up probe: slot ctx vs golden template at depth offsets.
                        for (i, off) in [0x1000u64, 0x1_0000, 0x8_0000].iter().enumerate() {
                            self.note(0x4d58_0880 + i as u32, self.pramin_read32(slot.vram + off));
                            self.note(0x4d58_0890 + i as u32, self.pramin_read32(self.gr_ctx_vram + off));
                        }
                    }
                    // Instance block words stock writes (`_nv028300rm`): PDB, limit, signature,
                    // subdevice mask, ChID, and the RAMFC GP_PUT/GP_GET slots.
                    self.note(0x4d58_00c8, self.pramin_read32(inst + 0x200));
                    self.note(0x4d58_00c9, self.pramin_read32(inst + 0x204));
                    self.note(0x4d58_00ca, self.pramin_read32(inst + 0x208));
                    self.note(0x4d58_00cb, self.pramin_read32(inst + 0x10));
                    self.note(0x4d58_00cc, self.pramin_read32(inst + 0x94));
                    self.note(0x4d58_00cd, self.pramin_read32(inst + 0xe8));
                    self.note(0x4d58_00ce, self.pramin_read32(inst + 0x00));
                    self.note(0x4d58_00cf, self.pramin_read32(inst + 0x14));
                    // Walk the channel's own page directory for the GPFIFO VA the RAMFC
                    // publishes (`+0x48` = byte address low, `+0x4c` = byte address
                    // 39:32 | log2(entries) << 16). A bound channel whose GPFIFO VA is
                    // unmapped fetches nothing at all: no PBDMA progress, no GP_PUT advance.
                    let ramfc_lo = self.pramin_read32(inst + 0x48);
                    let ramfc_hi = self.pramin_read32(inst + 0x4c);
                    let gpfifo_va = u64::from(ramfc_lo) | (u64::from(ramfc_hi & 0xffff) << 32);
                    let w200 = self.pramin_read32(inst + 0x200);
                    let w204 = self.pramin_read32(inst + 0x204);
                    let pdb_phys = u64::from(w200 & 0xffff_f000) | (u64::from(w204 & 0xff) << 32);
                    self.note(0x4d58_02c0, pdb_phys as u32);
                    self.note(0x4d58_02c1, (pdb_phys >> 32) as u32);
                    self.note(0x4d58_02c2, gpfifo_va as u32);
                    self.note(0x4d58_02c3, (gpfifo_va >> 32) as u32);
                    self.note_va_walk(0x4d58_02c4, pdb_phys, gpfifo_va);
                    // The measured small page carrying the pushbuffer (`0x2_02b0_0000` in the
                    // ioctl trace) is in the same space: if either walk comes back
                    // `aperture = Invalid`, the directory itself is the blocker.
                    self.note_va_walk(0x4d58_02d4, pdb_phys, 0x2_02b0_0000);
                    // Probe 19: entry0's own pushbuffer VA (0x2_0020_0000 in the
                    // probes 16+17 CPU dumps) and the semaphore page were never
                    // verified mapped in this PDB.
                    self.note_va_walk(0x4d58_02e4, pdb_phys, 0x2_0020_0000);
                    self.note_va_walk(0x4d58_02f4, pdb_phys, 0x2_02a0_f000);
                    // Bring-up probe: the GR main-context VA GPCCS loads through this
                    // PDB (promote main_va) must decode to the group slot ctx phys.
                    let main_va_poll = MAIN_VA_WATCH.load(Ordering::Relaxed);
                    // Probe 12 (2026-12-22): probe 11 fired on the first poll
                    // (wrong channel; PRI-fault reads). Gate on the libcuda
                    // promote having happened (main_va_poll != 0) and GP_PUT
                    // >= 1, then dump GPFIFO entries 0..3 and entry0/entry1
                    // pushbuffer heads once. Notes as probe 11; 1302 = entries
                    // decoded count, 1303 = gp_phys valid.
                    let tree_root13 = unsafe { crate::uvm_node::legacy_tree_root(self.gpu_id) };
                    if main_va_poll != 0
                        && tree_root13 != 0
                        && pdb_phys == tree_root13
                        && self.pramin_read32(userd + 0x8c) >= 1
                    {
                        use core::sync::atomic::AtomicBool;
                        static PFIFO_DUMPED: AtomicBool = AtomicBool::new(false);
                        if !PFIFO_DUMPED.swap(true, Ordering::Relaxed) {
                            let translate = |va: u64| -> u64 {
                                let Ok(w) = mmu_v1::walk_va(va, 16) else {
                                    return u64::MAX;
                                };
                                let dec = mmu_v1::decode_pde_multi(
                                    self.pramin_peek64(pdb_phys + 8 * u64::from(w.pde_index)),
                                );
                                if dec.addr_small == 0 {
                                    return u64::MAX;
                                }
                                let pte = mmu_v1::decode_pte(self.pramin_peek64(
                                    dec.addr_small + 8 * u64::from(w.small_pte_index),
                                ));
                                if pte.valid {
                                    pte.phys_addr + (va & 0xfff)
                                } else {
                                    u64::MAX
                                }
                            };
                            // Probe 14: PRAMIN faults at gpfifo phys
                            // 0xffc00000 (top of FB); read GPFIFO + pushbuffers
                            // through BAR1 instead.
                            // GPFIFO lives in host sysmem (SysMemCoh PTE):
                            // BAR1 fails there, fall back to ioremap reads.
                            let read32 = |phys: u64| -> u32 {
                                let mut v = 0u32;
                                if crate::bar1_bringup::read_vram32(self.pci, phys, &mut v) {
                                    v
                                } else if crate::bar1_bringup::sysmem_read32(phys, &mut v) {
                                    v
                                } else {
                                    0xffff_ffff
                                }
                            };
                            let gp_phys = translate(gpfifo_va);
                            self.note(0x4d58_1303, u32::from(gp_phys != u64::MAX));
                            self.note(0x4d58_1304, (pdb_phys >> 12) as u32);
                            self.note(0x4d58_1305, (tree_root13 >> 12) as u32);
                            self.note(0x4d58_1306, (gpfifo_va >> 12) as u32);
                            self.note(
                                0x4d58_1307,
                                self.pramin_read32(userd + 0x8c)
                                    | (self.pramin_read32(userd + 0x88) << 16),
                            );
                            self.note(0x4d58_1300, gp_phys as u32);
                            self.note(0x4d58_1301, (gp_phys >> 32) as u32);
                            let mut entry_va = [0u64; 2];
                            let mut decoded = 0u32;
                            if gp_phys != u64::MAX {
                                for e in 0..4u64 {
                                    let w0 = read32(gp_phys + 8 * e);
                                    let w1 = read32(gp_phys + 8 * e + 4);
                                    self.note(0x4d58_1310 + 2 * e as u32, w0);
                                    self.note(0x4d58_1311 + 2 * e as u32, w1);
                                    if (w0 & 0xfff0_0000) != 0xbad0_0000 {
                                        decoded += 1;
                                    }
                                    if e < 2 {
                                        entry_va[e as usize] = u64::from(w0 & !3)
                                            | (u64::from(w1 & 0xff) << 32);
                                    }
                                }
                                for (idx, (walk_id, words_id)) in [
                                    (0x4d58_1600u32, 0x4d58_1700u32),
                                    (0x4d58_1500, 0x4d58_1400),
                                ]
                                .iter()
                                .enumerate()
                                {
                                    let va = entry_va[idx];
                                    self.note_va_walk(*walk_id, pdb_phys, va);
                                    let phys = translate(va);
                                    self.note(walk_id + 0x20, phys as u32);
                                    self.note(walk_id + 0x21, (phys >> 32) as u32);
                                    if phys != u64::MAX {
                                        for i in 0..32u64 {
                                            let w = read32(phys + 4 * i);
                                            self.note(words_id + i as u32, w);
                                        }
                                    }
                                }
                            }
                            self.note(0x4d58_1302, decoded);
                        }
                    }
                    // Bring-up probe: watch values + pre-walk checked read of the slot.
                    self.note(0x4d58_003e, (main_va_poll >> 12) as u32);
                    self.note(
                        0x4d58_003f,
                        (CTX_PHYS_WATCH.load(Ordering::Relaxed) >> 12) as u32,
                    );
                    if main_va_poll != 0 {
                        let slot_pre =
                            pdb_phys + 8 * u64::from((main_va_poll >> 26) & 0x3fff);
                        let pre_lo = self
                            .pramin_read64_checked(slot_pre)
                            .map(|v| v as u32)
                            .unwrap_or(0xffff_ffff);
                        self.note(0x4d58_0041, pre_lo);
                        self.note(0x4d58_0042, self.pramin_peek64(slot_pre) as u32);
                    }
                    self.note_va_walk(
                        0x4d58_08c0,
                        pdb_phys,
                        if main_va_poll != 0 { main_va_poll } else { 0xf002_0000 },
                    );
                    // Bring-up probe: PB0 tail semaphore VA (0x02a0fff0) must be mapped
                    // in this PDB or the GR faults on the release write.
                    let sema_va_poll = crate::uvm_node::sema_watch_va();
                    self.note(0x4d58_0b21, (sema_va_poll >> 12) as u32);
                    self.note_va_walk(
                        0x4d58_0b20,
                        pdb_phys,
                        if sema_va_poll != 0 { sema_va_poll } else { 0x1_02a0_f000 },
                    );
                    // Bring-up probe: semaphore page contents via its CPU pointer
                    // (release payload 2 + seq 1 at +0xff0 when PB0 tail executed).
                    let sema_cpu = crate::uvm_node::sema_watch_cpu();
                    self.note(0x4d58_0750, sema_cpu as u32);
                    if sema_cpu != 0 {
                        for i in 0..4u32 {
                            let w = unsafe {
                                core::ptr::read_volatile(
                                    (sema_cpu as *const u32).add(0x3fc_usize + i as usize),
                                )
                            };
                            self.note(0x4d58_0751 + i, w);
                        }
                    }
                    // Bring-up probe: GR interrupt + FE ctxsw state.
                    self.note(0x4d58_0b30, self.rd32(0x40_0100));
                    self.note(0x4d58_0b31, self.rd32(0x40_4154));
                    let user_state_poll = self.rd32(0x40_4170);
                    self.note(0x4d58_0b32, user_state_poll);
                    // Probe 5 (2026-12-22): pagepool/attrib CB regs are never
                    // host-programmed at runtime (probe 3 did bundle only); the
                    // VRAM patch list that should carry them may never replay.
                    // Sample them every poll, then one-shot the full stock
                    // commit_global_buffers with runtime VAs (post-load).
                    // 0x4d58_0c00..03 = 0x40800c/0x408010/0x418810/0x4064cc,
                    // 0x4d58_0c04 = commit ret, 0x4d58_0c05..08 = same regs post.
                    self.note(0x4d58_0c00, self.rd32(0x40_800c));
                    self.note(0x4d58_0c01, self.rd32(0x40_8010));
                    self.note(0x4d58_0c02, self.rd32(0x41_8810));
                    self.note(0x4d58_0c03, self.rd32(0x40_64cc));
                    {
                        use core::sync::atomic::AtomicBool;
                        static PP_TRIED: AtomicBool = AtomicBool::new(false);
                        if !PP_TRIED.swap(true, Ordering::Relaxed) {
                            let g = self.legacy_globals;
                            let buffers =
                                nv_rs_core::gpu::gr_golden_gm200::Buffers {
                                    pagepool_va: g[1].0,
                                    pagepool_bytes: g[1].2,
                                    bundle_va: g[0].0,
                                    attrib_va: g[2].0,
                                };
                            let ok = nv_rs_core::gpu::gr_golden_gm200::commit_global_buffers(
                                self,
                                &buffers,
                                &nv_rs_core::gpu::gr_golden_gm200::Sizes::gm200_defaults(),
                                &nv_rs_core::gpu::gr_golden_gm200::Geometry::default(),
                            );
                            self.note(0x4d58_0c04, u32::from(ok));
                            self.note(0x4d58_0c05, self.rd32(0x40_800c));
                            self.note(0x4d58_0c06, self.rd32(0x40_8010));
                            self.note(0x4d58_0c07, self.rd32(0x41_8810));
                            self.note(0x4d58_0c08, self.rd32(0x40_64cc));
                        }
                    }
                    // Bring-up probe: FE bundle/method pointers (load progress).
                    self.note(0x4d58_0b33, self.rd32(0x40_0200));
                    self.note(0x4d58_0b34, self.rd32(0x40_4488));
                    // Bring-up probe: GPCCS/FECS exception + GPCCS scratch0 (ctxsw load state).
                    self.note(0x4d58_0b35, self.rd32(0x41_a0d0));
                    self.note(0x4d58_0b36, self.rd32(0x41_a040));
                    self.note(0x4d58_0b37, self.rd32(0x40_90d0));
                    // Bring-up probe: bundle CB bases (FE bundle load source).
                    self.note(0x4d58_0b38, self.rd32(0x40_8004));
                    self.note(0x4d58_0b39, self.rd32(0x40_8008));
                    self.note(0x4d58_0b3a, self.rd32(0x41_8e24));
                    self.note(0x4d58_0b3b, self.rd32(0x41_8e28));
                    self.note(0x4d58_0b3c, self.rd32(0x40_0208));
                    // Bring-up probe: RAMFC VEID words — PBDMA-stamped VEID vs promoted ctx.
                    let loaded_inst = u64::from(self.rd32(0x2680) & 0x7fff_ffff) << 12;
                    self.note(
                        0x4d58_0bb0,
                        self.pramin_read32(loaded_inst + 0x218) & 0x3f,
                    );
                    let watched_inst = u64::from(self.rd32(CCSR_BASE) & 0x0fff_ffff) << 12;
                    self.note(0x4d58_0bb1, self.pramin_read32(watched_inst + 0x218) & 0x3f);
                    // Bring-up probe: FE/GR exception status (create_golden reads
                    // 0x40060c as FE/class error code).
                    self.note(0x4d58_0ba0, self.rd32(0x40_060c));
                    self.note(0x4d58_0ba1, self.rd32(0x40_0108));
                    self.note(0x4d58_0ba2, self.rd32(0x40_0110));
                    self.note(0x4d58_0ba3, self.rd32(0x40_9c18));
                    // Bring-up probe: one-shot dump of the legacy bundle CB (globals[0])
                    // — did the golden-activation sw_bundle_init stores land?
                    {
                        use core::sync::atomic::AtomicBool;
                        static DUMPED: AtomicBool = AtomicBool::new(false);
                        if !DUMPED.swap(true, Ordering::Relaxed) {
                            let (cb_va, cb_phys, _sz) = self.legacy_globals[0];
                            self.note(0x4d58_0b90, (cb_va >> 12) as u32);
                            self.note(0x4d58_0b91, (cb_phys >> 12) as u32);
                            for i in 0..16u64 {
                                let w = self
                                    .pramin_read64_checked(cb_phys + 8 * i)
                                    .unwrap_or(u64::MAX);
                                self.note(0x4d58_0b92 + 2 * i as u32, w as u32);
                                self.note(0x4d58_0b93 + 2 * i as u32, (w >> 32) as u32);
                            }
                        }
                    }
                    // Bring-up probe: FE trap/bundle-data + GPCCS scratch1/intr + bundle CB walk.
                    self.note(0x4d58_0b40, self.rd32(0x40_4100));
                    self.note(0x4d58_0b41, self.rd32(0x40_4104));
                    self.note(0x4d58_0b42, self.rd32(0x40_0204));
                    self.note(0x4d58_0b43, self.rd32(0x41_a044));
                    self.note(0x4d58_0b44, self.rd32(0x41_a018));
                    // Bring-up probe (one-shot): global bundle CB content around the
                    // graphics/compute table boundary (0xb197 / 0xb1c0) — did the
                    // activation's sw_bundle_init populate the compute class area?
                    static CB_DUMPED: AtomicU32 = AtomicU32::new(0);
                    if CB_DUMPED.swap(1, Ordering::Relaxed) == 0 {
                        let cb_phys = if self.legacy_globals[0].1 != 0 {
                            self.legacy_globals[0].1
                        } else {
                            self.bundle_cb_phys
                        };
                        self.note(0x4d58_0bc0, (cb_phys >> 12) as u32);
                        for (i, off) in [
                            0xb190u64, 0xb198, 0xb1a0, 0xb1a8, 0xb1b0, 0xb1b8, 0xb1c0, 0xb1c8,
                        ]
                        .into_iter()
                        .enumerate()
                        {
                            let w = self
                                .pramin_read64_checked(cb_phys + off)
                                .unwrap_or(u64::MAX);
                            self.note(0x4d58_0bc1 + 2 * i as u32, w as u32);
                            self.note(0x4d58_0bc2 + 2 * i as u32, (w >> 32) as u32);
                        }
                        // Bring-up probe: nonzero map of the whole legacy CB span —
                        // which offsets did the activation actually populate?
                        {
                            let mut slot = 0u32;
                            let mut off = 0u64;
                            while off < 0x2_0000 && slot < 48 {
                                let w = self
                                    .pramin_read64_checked(cb_phys + off)
                                    .unwrap_or(0);
                                if w != 0 {
                                    self.note(0x4d58_0be0 + 2 * slot, off as u32);
                                    self.note(0x4d58_0be1 + 2 * slot, w as u32);
                                    slot += 1;
                                }
                                off += 8;
                            }
                            self.note(0x4d58_0bdf, slot);
                        }
                    }
                    self.note_va_walk(0x4d58_0b80, pdb_phys, 0x1_1801_0000);
                    if let Ok(w) = mmu_v1::walk_va(0x1_1801_0000, 16) {
                        let raw_pde = self.pramin_peek64(pdb_phys + 8 * u64::from(w.pde_index));
                        let dec = mmu_v1::decode_pde_multi(raw_pde);
                        if dec.addr_small != 0 {
                            let pte = mmu_v1::decode_pte(
                                self.pramin_peek64(dec.addr_small + 8 * u64::from(w.small_pte_index)),
                            );
                            if pte.valid {
                                for i in 0..4u64 {
                                    self.note(
                                        0x4d58_0b48 + i as u32,
                                        self.pramin_read64_checked(pte.phys_addr + 8 * i)
                                            .map(|v| v as u32)
                                            .unwrap_or(0xffff_ffff),
                                    );
                                }
                            }
                        }
                    }
                    // Bring-up probe: same walk in the active UVM tree root (may differ
                    // from the channel PDB if two directories exist).
                    let tree_root = unsafe { crate::uvm_node::legacy_tree_root(self.gpu_id) };
                    self.note(0x4d58_0034, (tree_root >> 12) as u32);
                    if tree_root != 0 {
                        self.note_va_walk(
                            0x4d58_08d0,
                            tree_root,
                            if main_va_poll != 0 { main_va_poll } else { 0xf002_0000 },
                        );
                    }
                    // Bring-up probe: if the main-ctx PDE vanished after promote,
                    // re-map it (diagnostic mitigation; counts each re-map).
                    if main_va_poll != 0 {
                        let ctx_phys = CTX_PHYS_WATCH.load(Ordering::Relaxed);
                        let ctx_size = CTX_SIZE_WATCH.load(Ordering::Relaxed);
                        if ctx_phys != 0 && ctx_size != 0 {
                            let slot =
                                pdb_phys + 8 * u64::from((main_va_poll >> 26) & 0x3fff);
                            if self.pramin_read64_checked(slot).unwrap_or(1) == 0 {
                                let res = self.uvm_map_range(
                                    pdb_phys,
                                    pdb_phys,
                                    main_va_poll,
                                    ctx_phys,
                                    ctx_size,
                                    true,
                                );
                                use core::sync::atomic::AtomicU32;
                                static REMAPS: AtomicU32 = AtomicU32::new(0);
                                let n = REMAPS.fetch_add(1, Ordering::Relaxed);
                                self.note(0x4d58_003c, n);
                                self.note(0x4d58_003d, u32::from(res.is_some()));
                            }
                        }
                    }
                    // Probe53: full libcuda instance-block dump (0x0..0x230)
                    // once, for word diff vs the test-channel instance.
                    {
                        use core::sync::atomic::{AtomicBool, Ordering};
                        static INSTDUMP_DONE: AtomicBool = AtomicBool::new(false);
                        if !INSTDUMP_DONE.swap(true, Ordering::Relaxed) {
                            for i in 0..140u32 {
                                let w = self.pramin_read32(inst + 4 * u64::from(i));
                                self.note(0x4d58_0d80 + i, w);
                            }
                        }
                    }
                    // Probe21: retry the PB0 countdown truncation every poll
                    // until it lands (promote may run before libcuda writes PB0).
                    {
                        use core::sync::atomic::{AtomicBool, Ordering};
                        static TRUNCATED: AtomicBool = AtomicBool::new(false);
                        if !TRUNCATED.load(Ordering::Relaxed)
                            && crate::uvm_node::debug_truncate_pb0(self.gpu_id)
                        {
                            TRUNCATED.store(true, Ordering::Relaxed);
                        }
                    }
                    // Probe40 (2026-12-23): stock GR trap service in the poll
                    // path (shape of _nv032696rm, proven in the test channel
                    // by probe39): the FE traps on VALUE-changing
                    // SET_CWD_REF_COUNTER writes (method 0x248) and stays
                    // trapped until serviced — toggle GR FIFO access
                    // (0x400500 bits 0+16, _nv033529rm), read trap regs,
                    // write-back-clear intr. Service at most 4 traps per poll
                    // (libcuda spins in RM_CONTROL, polls are frequent).
                    // Notes: 0x4d58_0c10 = services, 0c11 = last trap addr,
                    // 0c12 = last trap data. Probe41 widened the gate to any
                    // new trap but serviced only once: the change-gate then
                    // blocked re-service of the same (addr,data) and the FE
                    // never resumed. Probe42: NO change-gate — service on
                    // every poll while a trap is latched (≤4 per poll),
                    // mirroring the probe39 test-channel loop that passed.
                    {
                        use core::sync::atomic::{AtomicU32, Ordering};
                        static TRAP_SERVICES: AtomicU32 = AtomicU32::new(0);
                        for _ in 0..4 {
                            let ta = self.rd32(0x40_0704);
                            if ta == 0 {
                                break;
                            }
                            let td = self.rd32(0x40_0708);
                            // Probe54: GPCCS sets RAMFC PB_HEADER bit30 for
                            // sysmem-backed GPFIFO (libcuda only, probe53);
                            // FE traps at SET_OBJECT under it and FIFO-toggle
                            // service alone does not resume. Clear bit30 here.
                            let pbh = self.pramin_read32(inst + 0x84);
                            if pbh & 0x4000_0000 != 0 {
                                self.pramin_write32(inst + 0x84, pbh & !0x4000_0000);
                                self.note(0x4d58_0c13, pbh);
                            }
                            let cur = self.rd32(0x40_0500);
                            self.wr32(0x40_0500, cur & !0x10001);
                            let intr = self.rd32(0x40_0100);
                            if intr != 0 {
                                self.wr32(0x40_0100, intr);
                            }
                            self.wr32(0x40_0500, cur | 0x10001);
                            self.note(
                                0x4d58_0c10,
                                TRAP_SERVICES.fetch_add(1, Ordering::Relaxed) + 1,
                            );
                            self.note(0x4d58_0c11, ta);
                            self.note(0x4d58_0c12, td);
                        }
                        self.flush_bus();
                    }
                    // Probe23: one-shot live sweep at the libcuda stall (same
                    // WEDGE_REGS as the test channel + ctx shadow words).
                    // Notes 0x4d58_0e40+i live regs, +65..68 template shadow,
                    // +69..72 active slot shadow.
                    {
                        use core::sync::atomic::{AtomicBool, Ordering};
                        static SWEEP_DONE: AtomicBool = AtomicBool::new(false);
                        if !SWEEP_DONE.swap(true, Ordering::Relaxed) {
                            use nv_rs_core::gpu::test_channel_gm200::{
                                SHADOW_OFFSETS, WEDGE_REGS,
                            };
                            for (i, &reg) in WEDGE_REGS.iter().enumerate() {
                                let v = self.rd32(u64::from(reg));
                                self.note(0x4d58_0e40 + i as u32, v);
                            }
                            
                            // Probe56: FE MME store readbacks at the libcuda stall.
                            for (i, &(cls, idx)) in [
                                (0xb1c0u32, 0x92u32),
                                (0xb197, 0x92),
                                (0xb1c0, 0x80),
                                (0xb197, 0x80),
                                (0xb1c0, 0x6c0),
                                (0xb197, 0x6c0),
                                (0xb1c0, 0x0),
                                (0xb197, 0x0),
                            ]
                            .iter()
                            .enumerate()
                            {
                                self.wr32(0x40_4488, (idx << 16) | cls);
                                let v = self.rd32(0x40_448c);
                                self.note(0x4d58_0e20 + i as u32, v);
                            }
                            let base = 0x4d58_0e40 + WEDGE_REGS.len() as u32;
                            for (i, &off) in SHADOW_OFFSETS.iter().enumerate() {
                                let v = self.pramin_read32(self.gr_ctx_vram + off);
                                self.note(base + i as u32, v);
                            }
                            // Probe48: pagepool/attrib PDE walks (never dumped).
                            self.note_va_walk(0x4d58_0e90, pdb_phys, self.legacy_globals[1].0);
                            self.note_va_walk(0x4d58_0ea0, pdb_phys, self.legacy_globals[2].0);
                            if let Some(slot) =
                                self.tsg_gr_ctxs.iter().find(|s| s.active).map(|s| s.vram)
                            {
                                for (i, &off) in SHADOW_OFFSETS.iter().enumerate() {
                                    let v = self.pramin_read32(slot + off);
                                    self.note(base + SHADOW_OFFSETS.len() as u32 + i as u32, v);
                                }
                            }
                        }
                    }
                    // Bring-up probe: one-shot live replay of the aliased compute
                    // method-init list while the libcuda compute ctx is stalled
                    // (armed from poll 10, past the bring-up test channels).
                    crate::rmapi_engine::debug_alias_compute_replay(self.gpu_id, false); // probe20: poll replay disabled (too late); promote_ctx replays pre-doorbell
                    // Bring-up experiment: FE_CTXSW_HALT bit11 (0x800) reads set in
                    // every poll while GET==1 — clear it so FE can proceed (golden
                    // writes 0 during replay). Note 0b6e counts clears.
                    {
                        let halt = self.rd32(0x40_4154);
                        let get_now = self.rd32(0x40_0050);
                        self.note(0x4d58_0b6d, get_now);
                        self.note(0x4d58_0b6f, halt);
                        // Bring-up probe: FECS ctxsw-notification enable. gr_unload
                        // clears 0x409c24 after golden creation; FECS then never loads
                        // contexts on the first runlist switch. Note it, and restore
                        // 0xe0002 once (gr_load_sequence.rs:744 value) to test.
                        let fecs_notify = self.rd32(0x40_9c24);
                        self.note(0x4d58_0bc0, fecs_notify);
                        if fecs_notify != 0xe0002 {
                            self.wr32(0x40_9c24, 0xe0002);
                            self.note(0x4d58_0bc1, 1);
                        }
                        self.note(0x4d58_0bc2, self.rd32(0x40_4170));
                        if halt & 0x800 != 0 {
                            self.wr32(0x40_4154, halt & !0x800);
                            self.note(0x4d58_0b6e, 1);
                        }
                    }
                    // Bring-up probe: GPFIFO entry 0 + pushbuffer words, CPU-side.
                    crate::uvm_node::debug_dump_channel(self.gpu_id, false);
                    // PFIFO scheduling surface: the runlist block mask, the three gates a
                    // submission needs (PFIFO enable, GR→PBDMA assignment), the runlist
                    // interrupt status, and the PBDMA's own fault/pointer registers.
                    self.note(0x4d58_0540, self.rd32(0x2284));
                    self.note(0x4d58_0541, self.rd32(0x2630));
                    self.note(0x4d58_0542, self.rd32(0x2200));
                    self.note(0x4d58_0543, self.rd32(0x2208));
                    self.note(0x4d58_0544, self.rd32(0x220c));
                    self.note(0x4d58_0545, self.rd32(0x2210));
                    self.note(0x4d58_0546, self.rd32(0x40100));
                    self.note(0x4d58_0547, self.rd32(0x40120));
                    self.note(0x4d58_0548, self.rd32(0x40104));
                    self.note(0x4d58_0549, self.rd32(0x400c0));
                    self.note(0x4d58_054a, self.rd32(0x400c4));
                    self.note(0x4d58_054b, self.rd32(0x3080));
                    self.note(0x4d58_054c, self.rd32(0x2640));
                    self.note(0x4d58_054d, self.rd32(0x2100));
                    self.note(0x4d58_054e, self.rd32(0x2a00));
                    self.note(0x4d58_054f, self.rd32(0x2254));
                    // PBDMA-internal state for the stall the USERD fix moved inside the
                    // channel: what the PBDMA is acquiring/fetching, and its HCE interrupt
                    // pair, none of which any earlier run has read.
                    self.note(0x4d58_0590, self.rd32(0x40030));
                    self.note(0x4d58_0591, self.rd32(0x40048));
                    self.note(0x4d58_0592, self.rd32(0x4004c));
                    self.note(0x4d58_0593, self.rd32(0x40050));
                    self.note(0x4d58_0594, self.rd32(0x40148));
                    self.note(0x4d58_0595, self.rd32(0x4014c));
                    self.note(0x4d58_0596, self.rd32(0x40150));
                    self.note(0x4d58_0597, self.rd32(0x40154));
                    self.note(0x4d58_0598, self.rd32(0x40108));
                    self.note(0x4d58_0599, self.rd32(0x40140));
                    // Bring-up probe: FE/GPCCS/FECS engine state (PB0 execution stall).
                    // Mailbox0 is at base+0x800 on GM204 FECS/GPCCS (the working
                    // request_and_start query polls 0x409800).
                    self.note(0x4d58_0b00, self.rd32(0x409100));
                    self.note(0x4d58_0b01, self.rd32(0x409800));
                    self.note(0x4d58_0b02, self.rd32(0x41a100));
                    self.note(0x4d58_0b03, self.rd32(0x41a800));
                    self.note(0x4d58_0b04, self.rd32(0x400700));
                    self.note(0x4d58_0b05, self.rd32(0x41a104));
                    self.note(0x4d58_0b06, self.rd32(0x409104));
                    // GPCCS IMEM probe: loader stub at physical 0x5e00 (like FECS)
                    // vs app code at 0 — identifies why BOOTVEC reads 0.
                    for (i, off) in [0x5e00u32, 0x5e04, 0x5e08, 0x5e0c].iter().enumerate() {
                        self.wr32(0x41a180, *off);
                        self.note(0x4d58_0b07 + i as u32, self.rd32(0x41a184));
                    }
                    for (i, off) in [0u32, 4].iter().enumerate() {
                        self.wr32(0x41a180, *off);
                        self.note(0x4d58_0b0b + i as u32, self.rd32(0x41a184));
                    }
                    self.wr32(0x41a180, 0);
                    // Which channel/instance each engine has loaded (rnndb 0x680
                    // ENGINE_CHANNEL_INST, RO, one per engine slot): if GR (slot 0) shows
                    // nothing, the method crossbar has nowhere to deliver and the method
                    // pipeline stays BLOCKED with no fault.
                    for e in 0..8u32 {
                        self.note(0x4d58_05a0 + e, self.rd32(0x2680 + 4 * u64::from(e)));
                    }
                    self.note(0x4d58_05a8, self.rd32(0x400700));
                    // Latched PFIFO error words and the top-level dispatch masks.  These
                    // report bind/ctxsw/scheduling refusal independently of `0x2140`.
                    self.note(0x4d58_0560, self.rd32(0x252c));
                    self.note(0x4d58_0561, self.rd32(0x256c));
                    self.note(0x4d58_0562, self.rd32(0x259c));
                    self.note(0x4d58_0563, self.rd32(0x25a0));
                    self.note(0x4d58_0564, self.rd32(0x25a4));
                    self.note(0x4d58_0565, self.rd32(0x25a8));
                    self.note(0x4d58_0566, self.rd32(0x2204));
                    self.note(0x4d58_0567, self.rd32(0x2804));
                    self.note(0x4d58_0568, self.rd32(0x2808));
                    self.note(0x4d58_0569, self.rd32(0x280c));
                    self.note(0x4d58_056a, self.rd32(0x2648));
                    self.note(0x4d58_056b, self.rd32(0x2650));
                    self.note(0x4d58_056c, self.rd32(0x200));
                    self.note(0x4d58_056d, self.rd32(0x263c));
                }
                // CCSR status of every channel: bit 0 = bound, and the loaded-on-a-PBDMA
                // bits stock reads back as 0x11000001.
                for chid in 0..8u32 {
                    self.note(0x4d58_00c0 + chid, self.rd32(CCSR_BASE + 4 + 8 * u64::from(chid)));
                }
                // PFIFO scheduling state: the reason a bound channel is still not loaded.
                // Maxwell addresses only (`legacy_hal::fifo`): `0x262c` is
                // `NV_PFIFO_SCHED_DISABLE` (`_nv028126rm`, one bit per runlist).
                // These ids start at 0x200 because the runlist dump below computes
                // `0xd8 + b*12 + 2*e` and covers 0xd8..0xef: an earlier block at 0x4d58_00e0
                // was overwritten by that dump, so every value appeared twice with two
                // different meanings.
                self.note(0x4d58_0200, self.rd32(0x0000_262c));
                // PBDMA `p` owns `0x4_0000 + p*0x2000` (`NV_PPBDMA_BASE`/`STRIDE`). Its two
                // interrupt words are the addresses `clear_pfifo_pbdma_intrs` already reads
                // and W1Cs, so they are known to decode here; a block that does not exist
                // answers with a PRI fault word (`0xbad0_xxxx`) instead of a value.
                for p in 0..8u64 {
                    self.note(0x4d58_0201 + p as u32, self.rd32(0x4_0000 + p * 0x2000));
                    self.note(0x4d58_0209 + p as u32, self.rd32(0x4_0108 + p * 0x2000));
                    self.note(0x4d58_0211 + p as u32, self.rd32(0x4_0148 + p * 0x2000));
                }
                self.note(0x4d58_0219, (self.userd_prealloc >> 12) as u32);
                // FIFO capability and enable state. `0x2004` NV_PFIFO_CFG0 carries the
                // PBDMA count in bits 7:0, `0x2008` CFG1 the channel count, `0x204` the
                // PBDMA enable mask (`gk104_fifo_init_pbdmas` writes `(1 << nr) - 1`
                // there), and `0x2a04` is set to `0xbfffffff` with it. A zero `0x204`
                // means no PBDMA services any runlist, which would explain a bound and
                // enabled channel that is never loaded.
                self.note(0x4d58_0230, self.rd32(0x204));
                self.note(0x4d58_0231, self.rd32(0x2a04));
                self.note(0x4d58_0232, self.rd32(0x2004));
                self.note(0x4d58_0233, self.rd32(0x2008));
                self.note(0x4d58_0234, self.rd32(0x2140));
                // `0x2640 + 8*e` is the engine (ESCHED) status (`gk104_engn_status`):
                // busy bit 31, faulted 30, next tsg 28, next chid 27:16, chsw 15, save
                // 14, load 13, prev tsg 12, prev chid 11:0.
                for e in 0..4u64 {
                    self.note(0x4d58_0235 + e as u32, self.rd32(0x2640 + e * 8));
                }
                // Which slot holds this channel. The CCSR pair per chid is
                // (instance block address, control/status); the slot whose instance word
                // equals this channel's bind address is the slot it occupies, and its
                // control word carries the runlist id in bits 19:16 plus the enable bit
                // 0x400. Read past the channel count on purpose: the engine status named
                // chid 8 while only chid 0..7 were bound here.
                for chid in 0..12u64 {
                    self.note(0x4d58_0240 + 2 * chid as u32, self.rd32(0x80_0000 + 8 * chid));
                    self.note(0x4d58_0241 + 2 * chid as u32, self.rd32(0x80_0004 + 8 * chid));
                }
                // Runlist 0 (the client's) exactly as written: both buffers, first six entries.
                self.note(0x4d58_00d2, u32::from(self.runlist_flip[0]));
                self.note(0x4d58_00d3, self.runlist_write_pos);
                self.note(0x4d58_00d4, self.runlist_entries);
                for b in 0..2usize {
                    let buf = self.runlist_bufs[0][b];
                    self.note(0x4d58_00d0 + b as u32, (buf >> 12) as u32);
                    for e in 0..6u64 {
                        let w = self.vram_read64(buf + 8 * e).unwrap_or(u64::MAX);
                        let code = 0x4d58_00d8 + b as u32 * 12 + 2 * e as u32;
                        self.note(code, w as u32);
                        self.note(code + 1, (w >> 32) as u32);
                    }
                }
                // One-shot: the first poll that sees the VM fault (INTR0 bit 28) dumps the
                // loaded channel's instance block as built in FB and the raw PFIFO fault
                // region, to tell a bad instance image from a bad fetch.
                static INST_DUMPED: AtomicU32 = AtomicU32::new(0);
                if self.rd32(0x2100) & (1 << 28) != 0
                    && INST_DUMPED
                        .compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                {
                    let inst = u64::from(self.rd32(0x2680) & 0x7fff_ffff) << 12;
                    self.note(0x4d58_02c0, inst as u32);
                    self.note(0x4d58_02c1, (inst >> 32) as u32);
                    for i in 0..144u32 {
                        self.note(
                            0x4d58_0400 + i,
                            self.pramin_read32(inst + 4 * u64::from(i)),
                        );
                    }
                    for i in 0..12u32 {
                        self.note(0x4d58_02c2 + i, self.rd32(0x2580 + 4 * u64::from(i)));
                    }
                    for i in 0..16u32 {
                        self.note(0x4d58_02d2 + i, self.rd32(0x2800 + 4 * u64::from(i)));
                    }
                    // GPFIFO entries of the loaded channel and the pushbuffer the
                    // next entry points at, translated through its own PDB.
                    let gp_lo = self.pramin_read32(inst + 0x48);
                    let gp_hi = self.pramin_read32(inst + 0x4c);
                    let gp_va = u64::from(gp_lo) | (u64::from(gp_hi & 0xffff) << 32);
                    self.note(0x4d58_0500, gp_va as u32);
                    self.note(0x4d58_0501, (gp_va >> 32) as u32);
                    let pdb = u64::from(self.pramin_read32(inst + 0x200) & 0xffff_f000)
                        | (u64::from(self.pramin_read32(inst + 0x204) & 0xff) << 32);
                    let translate = |va: u64| -> Option<u64> {
                        let walk = mmu_v1::walk_va(va, 16).ok()?;
                        let dec = mmu_v1::decode_pde_multi(
                            self.pramin_peek64(pdb + 8 * u64::from(walk.pde_index)),
                        );
                        if dec.addr_small == 0 {
                            return None;
                        }
                        let pte = mmu_v1::decode_pte(
                            self.pramin_peek64(dec.addr_small + 8 * u64::from(walk.small_pte_index)),
                        );
                        if !pte.valid {
                            return None;
                        }
                        Some(pte.phys_addr + (va & 0xfff))
                    };
                    if let Some(gp_phys) = translate(gp_va) {
                        self.note(0x4d58_0502, gp_phys as u32);
                        let mut first_pb = false;
                        for e in 0..8u64 {
                            let w = self.vram_read64(gp_phys + 8 * e).unwrap_or(u64::MAX);
                            self.note(0x4d58_0504 + 2 * e as u32, w as u32);
                            self.note(0x4d58_0505 + 2 * e as u32, (w >> 32) as u32);
                            if e == 1 {
                                first_pb = true;
                                let pb_va = w & 0xff_ff_ff_f000;
                                self.note(0x4d58_0514, pb_va as u32);
                                self.note(0x4d58_0515, (pb_va >> 32) as u32);
                                if let Some(pb_phys) = translate(pb_va) {
                                    self.note(0x4d58_0516, pb_phys as u32);
                                    self.note(0x4d58_0517, (pb_phys >> 32) as u32);
                                    for i in 0..32u64 {
                                        self.note(
                                            0x4d58_0520 + i as u32,
                                            self.pramin_read32(pb_phys + 4 * i),
                                        );
                                    }
                                }
                            }
                        }
                        let _ = first_pb;
                    }
                }
            }
        }
        let fifo = self.rd32(0x2100);
        if fifo == u32::MAX {
            return;
        }
        if (fifo & 0x4000_0000) != 0 {
            let rl_evt = self.rd32(0x2a00);
            if rl_evt != 0 && rl_evt != u32::MAX {
                self.wr32(0x2a00, rl_evt);
            }
        }
        if (fifo & !0x4000_0000) != 0 {
            self.clear_pfifo_pbdma_intrs();
        }
        for _ in 0..64 {
            let gr_intr = self.rd32(0x40_0100);
            if gr_intr == 0 || gr_intr == u32::MAX {
                break;
            }
            if (gr_intr & 0x10) != 0 {
                let trap_addr = self.rd32(0x40_0704);
                let trap_data = self.rd32(0x40_0708);
                let method = trap_addr & 0x3ffc;
                let ctl = self.rd32(0x40_0500);
                self.wr32(0x40_0500, ctl | 0x1_0000);
                match method {
                    // NVC3C0_SET_RESERVED_SW_METHOD07 (`_nv033593rm`, slot +0xb70)
                    0x023c => match trap_data & 3 {
                        1 => {
                            let v = self.rd32(0x40_7024);
                            self.wr32(0x40_7024, v & !0x0200_0000);
                        }
                        2 => {
                            let v = self.rd32(0x40_7024);
                            self.wr32(0x40_7024, v | 0x0200_0000);
                        }
                        _ => {}
                    },
                    // NVC3C0_SET_RESERVED_SW_METHOD06 (`_nv033606rm`, slot +0xb60)
                    0x0238 => {
                        let mut v = self.rd32(0x41_9bf0);
                        if (trap_data & 2) != 0 {
                            v |= 0x20;
                        } else {
                            v &= !0x20;
                        }
                        if (trap_data & 4) != 0 {
                            v |= 0x400;
                        } else {
                            v &= !0x400;
                        }
                        self.wr32(0x41_9bf0, v);
                    }
                    // NVC3C0_SET_RESERVED_SW_METHOD12 (`_nv033585rm`, slot +0xb78)
                    0x0250 => {
                        let v = self.rd32(0x41_9bf0);
                        let next = if (trap_data & 1) != 0 {
                            v | 0x1000_0000
                        } else {
                            v & !0x1000_0000
                        };
                        self.wr32(0x41_9bf0, next);
                    }
                    _ => {}
                }
                self.wr32(0x40_0100, 0x10);
            }
            let other = gr_intr & !0x10;
            if other != 0 {
                self.wr32(0x40_0100, other);
            }
            let ctl = self.rd32(0x40_0500);
            if (ctl & 1) == 0 {
                self.wr32(0x40_0500, ctl | 1);
            }
        }
    }
}

/// Probe59: sysmem-backed test work buffer `(dma, cpu, bytes)`; Vram
/// accesses inside the range route to the CPU mapping (variant23 only).
static mut SYSWORK: Option<(u64, usize, u64)> = None;
static SYSWORK_TAKEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn syswork_cpu(phys: u64) -> Option<usize> {
    match unsafe { *ptr::addr_of!(SYSWORK) } {
        Some((dma, cpu, bytes)) if phys >= dma && phys - dma < bytes => {
            Some(cpu + (phys - dma) as usize)
        }
        _ => None,
    }
}

impl nv_rs_core::gpu::golden_run_gm200::Vram for LiveEngine {
    #[inline(never)]
    fn alloc(&mut self, bytes: u64, align: u64) -> Option<u64> {
        // Probe59: the test channel's work buffer (first WORK_BYTES alloc)
        // becomes a DMA-coherent sysmem block under variant23, mimicking
        // libcuda's sysmem GPFIFO/pushbuffer backing.
        if bytes == 0x4000 && unsafe { nv_rs_test_pb_variant() } == 23
            && !SYSWORK_TAKEN.swap(true, Ordering::Relaxed)
        {
            let mut dma = 0u64;
            let mut cpu: *mut c_void = ptr::null_mut();
            if unsafe { nv_rs_test_sysmem_block(self.gpu_id, bytes, &mut dma, &mut cpu) } == 0
                && dma != 0
                && !cpu.is_null()
            {
                unsafe { *ptr::addr_of_mut!(SYSWORK) = Some((dma, cpu as usize, bytes)) };
                return Some(dma);
            }
        }
        self.alloc_vram(bytes, align)
    }
    #[inline(never)]
    fn zero(&mut self, phys: u64, bytes: u64) {
        if let Some(cpu) = syswork_cpu(phys) {
            let mut off = 0u64;
            while off < bytes {
                unsafe { core::ptr::write_volatile((cpu as *mut u32).add((off / 4) as usize), 0) };
                off += 4;
            }
            return;
        }
        self.pramin_zero(phys, bytes);
    }
    #[inline(never)]
    fn write32(&mut self, phys: u64, value: u32) {
        if let Some(cpu) = syswork_cpu(phys) {
            unsafe { core::ptr::write_volatile(cpu as *mut u32, value) };
            return;
        }
        self.pramin_write32(phys, value);
    }
    #[inline(never)]
    fn read32(&mut self, phys: u64) -> u32 {
        if let Some(cpu) = syswork_cpu(phys) {
            return unsafe { core::ptr::read_volatile(cpu as *const u32) };
        }
        self.pramin_read32(phys)
    }
    fn copy(&mut self, dst: u64, src: u64, bytes: u64) {
        self.pramin_copy(dst, src, bytes);
        self.flush_bus();
    }
    fn flush(&mut self) {
        self.flush_bus();
    }
}

/// Golden context creation for a legacy (Maxwell/Pascal) activation.
#[derive(Clone, Copy)]
pub enum LegacyGolden<'a> {
    /// Not built for this chip or mode: the engine activates without a golden image.
    NotApplicable,
    /// GM200 with the PMU RTOS (maxwell_wpr=2): required, with the netlist lists when
    /// they could be loaded. The engine stays inactive when this fails. GM204
    /// (non-LS, any wpr) arms the same way and additionally carries the FECS
    /// engine view for the direct image load (`gr_fecs_direct`).
    Gm200(Option<GoldenFeed<'a>>),
}

/// The netlist-derived payloads the golden run consumes: the three replay
/// lists and the FECS instruction/data image (`gr_images::Images::fecs`).
#[derive(Clone, Copy)]
pub struct GoldenFeed<'a> {
    pub lists: nv_rs_core::gpu::golden_run_gm200::Lists<'a>,
    pub fecs: nv_rs_core::gpu::gr_images::Engine<'a>,
}

/// GM200 test channel diagnostics as bring-up notes 0x4348_0015 + index.
/// Bring-up probe: per-run Report note offset (graphics 0, compute 0x800) so the
/// two runs' report blocks don't overwrite each other.
static TEST_REPORT_OFFSET: AtomicU32 = AtomicU32::new(0);

/// Bring-up probe: aliased compute-class sw_method_init list (class bytes
/// rewritten 0xb197 -> 0xb1c0), stashed at golden creation for a one-shot
/// live replay from the poll path while the compute ctx is current.
static mut ALIAS_LIST: [u8; 0x2b00] = [0; 0x2b00];
static ALIAS_LEN: AtomicU32 = AtomicU32::new(0);
/// Probe29: native (unmodified) region-7 method-init list, stashed at
/// creation for the graphics test channel's pre-doorbell replay.
static mut NATIVE_LIST: [u8; 0x2b00] = [0; 0x2b00];
static NATIVE_LEN: AtomicU32 = AtomicU32::new(0);

/// One-shot live replay of the aliased compute method-init list via the FE
/// METHOD trigger, called from the poll block while the compute channel is
/// stalled. Note 0x4d58_0bd1 = entry count replayed.
pub(crate) fn debug_alias_compute_replay(gpu_id: u32, armed: bool) {
    use core::sync::atomic::{AtomicBool, Ordering};
    static DONE: AtomicBool = AtomicBool::new(false);
    if !armed || DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    let len = ALIAS_LEN.load(Ordering::Relaxed) as usize;
    if len == 0 || len > 0x2b00 {
        return;
    }
    // SAFETY: module-lifetime static, single-writer at creation, read here.
    let list = unsafe { core::slice::from_raw_parts(ptr::addr_of!(ALIAS_LIST).cast::<u8>(), len) };
    let mut last_data = 0u32;
    let mut first = true;
    let mut count = 0u32;
    for chunk in list[..len].as_chunks::<8>().0 {
        let addr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let data = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if first || data != last_data {
            self_note(gpu_id, nv_rs_core::gpu::gr_golden::FE_METHOD_DATA, data);
            last_data = data;
            first = false;
        }
        self_note(gpu_id, nv_rs_core::gpu::gr_golden::FE_METHOD_ADDR, addr | 0x8000_0000);
        count += 1;
    }
    unsafe {
        if let Some(eng) =
            (&*core::ptr::addr_of!(crate::rmapi_node::LIVE_ENGINES)).by_gpu(gpu_id)
        {
            eng.note(0x4d58_0bd1, count);
        }
    }
}

fn self_note(gpu_id: u32, reg: u32, value: u32) {
    unsafe {
        if let Some(eng) = (&*core::ptr::addr_of!(crate::rmapi_node::LIVE_ENGINES)).by_gpu(gpu_id) {
            eng.wr32(u64::from(reg), value);
        }
    }
}

impl nv_rs_core::gpu::test_channel_gm200::Report for LiveEngine {
    fn report(&mut self, index: usize, value: u32) {
        unsafe {
            nv_rs_bringup_note(
                self.pci,
                NOTE_TEST_CHANNEL
                    + 0x14
                    + TEST_REPORT_OFFSET.load(Ordering::Relaxed)
                    + index as u32,
                value,
            );
        }
    }
}

/// PCI BAR1 for the GM200 test channel USERD (`test_channel_gm200::Bar1`).
impl nv_rs_core::gpu::test_channel_gm200::Bar1 for LiveEngine {
    fn bar1_map(&mut self, offset: u64, bytes: u64) -> bool {
        unsafe { nv_rs_pci_bar1_map(self.pci, offset, bytes) == 0 }
    }
    fn bar1_write32(&mut self, offset: u64, value: u32) -> bool {
        unsafe { nv_rs_pci_bar1_write32(self.pci, offset, value) == 0 }
    }
    fn bar1_unmap(&mut self) {
        unsafe { nv_rs_pci_bar1_unmap(self.pci) };
    }
}

impl nv_rs_core::gpu::gr_golden::Io for LiveEngine {
    fn read32(&mut self, offset: u32) -> u32 {
        self.rd32(u64::from(offset))
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.wr32(u64::from(offset), value);
    }
    fn delay_us(&mut self, microseconds: u32) {
        unsafe { nv_rs_os_busy_us(microseconds) };
    }
}

impl RegisterIo for LiveEngine {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        Ok(self.rd32(u64::from(offset)))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.wr32(u64::from(offset), value);
        Ok(())
    }
}

#[inline]
fn runlist_wait_loop(mut read_eng_rl: impl FnMut() -> u32, mut delay_1us: impl FnMut()) -> bool {
    for _ in 0..50_000 {
        let v = read_eng_rl();
        if v == u32::MAX {
            return false;
        }
        if (v & (1 << 20)) == 0 {
            return true;
        }
        delay_1us();
    }
    false
}

#[inline]
fn preempt_wait_loop(
    timeout_us: Option<u32>,
    mut read_preempt: impl FnMut() -> u32,
    mut delay_1us: impl FnMut(),
) -> NvStatus {
    let budget = timeout_us.unwrap_or(50_000);
    let mut elapsed = 0u32;
    loop {
        let v = read_preempt();
        if v == u32::MAX {
            return NvStatus(0x65);
        }
        if (v & (1 << 20)) == 0 {
            return status::OK;
        }
        if elapsed >= budget {
            return NvStatus(0x65);
        }
        delay_1us();
        elapsed += 1;
    }
}

impl Engine for LiveEngine {
    fn present(&self, gpu: u32) -> bool {
        self.active && self.gpu_id == gpu
    }

    fn kernel_ids(&mut self, _gpu: u32) -> KernelIds {
        KernelIds {
            channel_blocks: 0,
            groups: 0,
            channels: self.num_channels,
        }
    }

    fn engine_runlist(&mut self, _gpu: u32, engine: u32) -> Option<u32> {
        // GM200: the GPU's own PTOP table (the M40 has CE2, the GR copy engine, on the
        // GR runlist and CE0/CE1 on runlists 4/5). Other chips keep the table below.
        if self.uses_mmu_v1() {
            if self.ptop_runlists.is_none() {
                // Only a complete scan is cached; a failed read is retried next time.
                self.ptop_runlists =
                    nv_rs_core::gpu::ptop_legacy::runlists(|offset| self.rd32(u64::from(offset)));
            }
            return self.ptop_runlists.and_then(|table| table.get(engine));
        }
        // GV100 PTOP device-info table (BAR0 0x22700, verified on physical 0000:b3:00.0):
        // - Runlist 0: GR0 (0x01), CE0 (0x09), CE1 (0x0a)
        // - Runlist 1: NVDEC0 (0x13)
        // - Runlist 2: NVENC0 (0x1b)
        // - Runlist 3: SEC2 (0x26)
        // - Runlist 4: NVENC1 (0x1c)
        // - Runlist 5: NVENC2 (0x1d)
        // - Runlists 6..=12: CE2..CE8 (0x0b..=0x11)
        match engine {
            // Maxwell: CE2 (engine 11) is GRCE and shares runlist 0 with GR0.
            11 if matches!(self.arch_mode, EngineArchMode::Maxwell(_)) => Some(0),
            9..=17
                if matches!(
                    self.arch_mode,
                    EngineArchMode::Pascal(ChipId::Gp100 | ChipId::Gp102 | ChipId::Gp104)
                ) =>
            {
                let words = (0..64).map(|index| {
                    let offset = mmu_v1::NV_PTOP_DEVICE_INFO_BASE + index * 4;
                    let mut word = 0;
                    // Preserve BAR0 read failures instead of treating them as empty PTOP slots.
                    if unsafe { nv_rs_pci_read32(self.pci, u64::from(offset), &mut word) } == 0 {
                        word
                    } else {
                        u32::MAX
                    }
                });
                legacy_fifo::pascal_copy_runlists(words)?[(engine - 9) as usize].map(u32::from)
            }
            1 | 9 | 10 => Some(0),
            11..=17 => Some(engine - 5),
            0x13 => Some(1),
            0x1b => Some(2),
            0x26 => Some(3),
            0x1c => Some(4),
            0x1d => Some(5),
            _ => None,
        }
    }

    fn ramfc_policy(&mut self, _gpu: u32) -> RamfcPolicy {
        RamfcPolicy {
            // The stock trace (`channel_tests.rs` 28-word capture) writes RAMFC +0xf4 =
            // 0x1120 on the client channel (its +0x08 is the client USERD and +0xe8 its
            // chid): bit 8 set. The earlier policy guessed `false` because the REA notes
            // only established the bit on kernel channels ("its value for a client channel
            // is not established"). Run 8 stalled a BUSY PBDMA inside channel processing
            // with every other RAMFC word stock-identical, so take the traced value.
            flag_3f9: true,
            engine_mode_84c: Some(2),
            subdevice: 0,
        }
    }

    fn timestamp(&mut self, _gpu: u32) -> [u32; 2] {
        for _ in 0..8 {
            let hi1 = self.rd32(TIMER_HI_REG);
            let lo = self.rd32(TIMER_LO_REG);
            let hi2 = self.rd32(TIMER_HI_REG);
            if hi1 == hi2 {
                return [hi1, lo];
            }
        }
        [self.rd32(TIMER_HI_REG), self.rd32(TIMER_LO_REG)]
    }

    fn dummy_page(&mut self, _gpu: u32) -> Option<u64> {
        (self.dummy_page != 0).then_some(self.dummy_page)
    }

    fn default_page_dir(&mut self, _gpu: u32) -> Option<u64> {
        self.ensure_rm_default_pdb()
    }

    fn map_default_sysmem(
        &mut self,
        _gpu: u32,
        va: u64,
        os_token: u64,
        start_page: u64,
        page_count: u64,
    ) -> NvStatus {
        if self
            .map_rm_default_sysmem(va, os_token, start_page, page_count)
            .is_some()
        {
            status::OK
        } else {
            status::NO_MEMORY
        }
    }

    fn map_default_vram(
        &mut self,
        _gpu: u32,
        va: u64,
        vram_phys: u64,
        size: u64,
        pte_kind: u8,
    ) -> NvStatus {
        if self
            .map_rm_default_vram(va, vram_phys, size, pte_kind)
            .is_some()
        {
            status::OK
        } else {
            status::NO_MEMORY
        }
    }

    fn unmap_default_vram(&mut self, _gpu: u32, va: u64, size: u64) {
        self.unmap_rm_default_vram(va, size);
    }

    fn unmap_default_vram_checked(
        &mut self,
        _gpu: u32,
        va: u64,
        size: u64,
        restore_sparse: bool,
    ) -> NvStatus {
        self.unmap_rm_default_vram_checked(va, size, restore_sparse)
    }

    #[allow(clippy::too_many_arguments)]
    fn map_space_sysmem_with_flags(
        &mut self,
        _gpu: u32,
        pdb_phys: u64,
        va: u64,
        os_token: u64,
        start_page: u64,
        page_count: u64,
        pte_kind: u8,
        read_only: bool,
        volatile: bool,
        restore_sparse: bool,
    ) -> NvStatus {
        // Bring-up probe: provider entry (pdb_phys must be 0=pendant default space).
        self.note(0x4d58_0b44, (pdb_phys >> 12) as u32);
        self.note(0x4d58_0b45, u32::from(pte_kind));
        if pdb_phys != 0 || pte_kind != 0 {
            return status::NOT_SUPPORTED;
        }
        match self.map_rm_default_sysmem_with_flags(
            va,
            os_token,
            start_page,
            page_count,
            read_only,
            volatile,
            restore_sparse,
        ) {
            Ok(()) => status::OK,
            Err(st) => st,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn map_space_vram_with_flags(
        &mut self,
        _gpu: u32,
        pdb_phys: u64,
        va: u64,
        vram_phys: u64,
        size: u64,
        pte_kind: u8,
        read_only: bool,
        volatile: bool,
        restore_sparse: bool,
    ) -> NvStatus {
        if pdb_phys != 0 {
            return status::NOT_SUPPORTED;
        }
        match self.map_rm_default_vram_with_flags(
            va,
            vram_phys,
            size,
            pte_kind,
            read_only,
            volatile,
            restore_sparse,
        ) {
            Ok(()) => status::OK,
            Err(st) => st,
        }
    }

    fn clear_last_map_unconfirmed(&mut self, _gpu: u32) {
        self.last_map_unconfirmed = false;
        self.last_map_touched_ptes = false;
    }

    fn take_last_map_unconfirmed(&mut self, _gpu: u32) -> bool {
        let was = self.last_map_unconfirmed;
        self.last_map_unconfirmed = false;
        was
    }

    fn take_last_map_touched_ptes(&mut self, _gpu: u32) -> bool {
        let was = self.last_map_touched_ptes;
        self.last_map_touched_ptes = false;
        was
    }

    fn last_map_unconfirmed(&self) -> bool {
        self.last_map_unconfirmed
    }

    fn method_buffers_alloc(
        &mut self,
        _gpu: u32,
        _group: u32,
    ) -> Result<[u64; RUNQUEUES], NvStatus> {
        let b0 = self.alloc_vram(0x1000, 0x1000).ok_or(status::NO_MEMORY)?;
        let b1 = self.alloc_vram(0x1000, 0x1000).ok_or(status::NO_MEMORY)?;
        self.pramin_zero(b0, 0x1000);
        self.pramin_zero(b1, 0x1000);
        Ok([b0, b1])
    }

    fn method_buffers_free(&mut self, _gpu: u32, group: u32) {
        for slot in self.tsg_gr_ctxs.iter_mut() {
            if slot.active && slot.group_id == group {
                slot.active = false;
            }
        }
    }

    fn instance_alloc(&mut self, _gpu: u32, _channel: u32) -> Result<Instance, NvStatus> {
        let addr = self.alloc_vram(0x1000, 0x1000).ok_or(status::NO_MEMORY)?;
        self.pramin_zero(addr, 0x1000);
        self.flush_bus();
        Ok(Instance {
            address: addr,
            aperture: Aperture::Video,
        })
    }

    fn instance_free(&mut self, _gpu: u32, _channel: u32, _instance: Instance) {}

    fn instance_begin(&mut self, _gpu: u32, _instance: Instance, _phase: Phase) -> NvStatus {
        if self.pramin_depth == 0 {
            self.saved_pramin = self.rd32(PRAMIN_WIN_REG);
        }
        self.pramin_depth += 1;
        status::OK
    }

    fn instance_end(&mut self, _gpu: u32, _instance: Instance, _phase: Phase) {
        self.flush_bus();
        self.pramin_depth = self.pramin_depth.saturating_sub(1);
        if self.pramin_depth == 0 {
            self.wr32(PRAMIN_WIN_REG, self.saved_pramin);
        }
    }

    fn instance_zero(
        &mut self,
        _gpu: u32,
        instance: Instance,
        offset: u32,
        bytes: u32,
    ) -> NvStatus {
        self.pramin_zero(instance.address + u64::from(offset), u64::from(bytes));
        status::OK
    }

    fn instance_write(&mut self, _gpu: u32, instance: Instance, words: &[(u32, u32)]) -> NvStatus {
        for &(offset, val) in words {
            self.pramin_write32(instance.address + u64::from(offset), val);
        }
        status::OK
    }

    fn instance_write64(
        &mut self,
        _gpu: u32,
        instance: Instance,
        offset: u32,
        value: u64,
    ) -> NvStatus {
        let base = instance.address + u64::from(offset);
        self.pramin_write32(base, value as u32);
        self.pramin_write32(base + 4, (value >> 32) as u32);
        status::OK
    }

    fn instance_flush(&mut self, _gpu: u32, _instance: Instance) {
        self.flush_bus();
    }

    fn instance_modify(
        &mut self,
        _gpu: u32,
        instance: Instance,
        offset: u32,
        clear: u32,
        set: u32,
    ) -> NvStatus {
        let addr = instance.address + u64::from(offset);
        let cur = self.pramin_read32(addr);
        self.pramin_write32(addr, (cur & !clear) | set);
        status::OK
    }

    fn pascal_userd_slot(&self, _gpu: u32, channel: u32) -> Result<Option<(u64, u64)>, NvStatus> {
        if !matches!(
            self.arch_mode,
            EngineArchMode::Pascal(ChipId::Gp100 | ChipId::Gp104)
        ) {
            return Ok(None);
        }
        let binding = self.live_pascal_userd().ok_or(status::NOT_SUPPORTED)?;
        let offset = u64::from(channel) * nv_rs_core::fifo::USERD_BYTES as u64;
        if channel >= self.num_channels || offset >= binding.bytes {
            return Err(status::INVALID_ADDRESS);
        }
        Ok(Some((binding.data, binding.data + offset)))
    }

    #[inline(never)]
    fn clear_pascal_userd_block(&mut self, _gpu: u32, userd: u64) -> NvStatus {
        use mmu_v2_pascal::Bar1VramSpan as Span;

        let Some(binding) = self.live_pascal_userd() else {
            return status::INVALID_STATE;
        };
        let page = userd & !(Span::PAGE - 1);
        if page < binding.data || page - binding.data >= binding.bytes {
            return status::INVALID_ADDRESS;
        }
        if self.pramin_zero_pascal_checked(page, Span::PAGE).is_err()
            || self.flush_pascal_bar1().is_err()
        {
            return status::INVALID_STATE;
        }
        for offset in (0..Span::PAGE).step_by(4) {
            if self.pramin_read32_checked(page + offset) != Some(0) {
                return status::INVALID_STATE;
            }
        }
        status::OK
    }

    fn userd_clear(&mut self, _gpu: u32, address: u64, bytes: u32) -> NvStatus {
        let slot_bytes = nv_rs_core::fifo::USERD_BYTES as u64;
        let internal = self
            .pascal_userd_bar1
            .is_some_and(|binding| (binding.data..binding.data + binding.bytes).contains(&address));
        if internal && (u64::from(bytes) != slot_bytes || address % slot_bytes != 0) {
            return status::INVALID_ARGUMENT;
        }
        if internal {
            if self
                .pramin_zero_pascal_checked(address, slot_bytes)
                .is_err()
                || self.flush_pascal_bar1().is_err()
                || self.pramin_read32_checked(address) != Some(0)
                || self.pramin_read32_checked(address + slot_bytes - 4) != Some(0)
            {
                return status::INVALID_STATE;
            }
        } else {
            self.pramin_zero(address, u64::from(bytes));
            self.flush_bus();
        }
        status::OK
    }

    fn userd_prealloc(&mut self, _gpu: u32, channels: u32) -> Result<u64, NvStatus> {
        // GM200 only: other chips keep USERD as a bare slot offset (the trait default).
        if !self.uses_mmu_v1() {
            return Ok(0);
        }
        if self.userd_prealloc == 0 {
            let bytes = (u64::from(channels.max(1)) * 512 + 0xfff) & !0xfff;
            let base = self.alloc_vram(bytes, 0x1000).ok_or(status::NO_MEMORY)?;
            self.pramin_zero(base, bytes);
            self.flush_bus();
            self.userd_prealloc = base;
            self.userd_bytes = bytes;
            // `0x2254` holds a *BAR1* address (`gk104_fifo_init`: `0x10000000 |
            // fifo->userd.bar1->addr >> 12`, a vma of the BAR1 VMM). On this GM204 the
            // legacy BAR1 instance is bound with a 256 MiB aperture, so the block's
            // framebuffer address (near the top of VRAM) is outside every address the
            // BAR1 can translate and the PBDMA's USERD base never resolves. Map the
            // block once through the BAR1 page table and publish that VA; the client's
            // later `map_video` requests for the same range return the same VA (see
            // `legacy_userd_bar1_offset`), so GP_PUT writes land where the snoop looks.
            self.userd_bar1_va = self.legacy_bar1_map_vram(base, bytes, false).unwrap_or(0);
            self.note(0x4d58_0583, (self.userd_bar1_va >> 12) as u32);
        }
        // KernelFifo PostLoad (`_nv040427rm` -> `_nv040417rm`): the host binds a
        // channel only with the USERD area's BAR1 address in `0x2254` (else bind error
        // 2, SNOOP_WITHOUT_BAR1, M40 2026-12-05) and learns of GP_PUT writes by
        // snooping BAR1 there. Publish the BAR1 VA of the block mapped above; the
        // raw framebuffer address is only a fallback for boards whose BAR1 aperture
        // covers all of VRAM (the M40 with 32 GiB). Rewritten when another path (the
        // test channel teardown) put it back.
        {
            let base_va = if self.userd_bar1_va != 0 {
                self.userd_bar1_va
            } else {
                self.userd_prealloc
            };
            let want = 0x1000_0000 | ((base_va >> 12) as u32 & 0x0fff_ffff);
            if self.rd32(0x2254) != want {
                self.wr32(0x2254, want);
                let _ = self.rd32(0x2254);
            }
            self.note(0x4d58_0584, self.rd32(0x2254));
        }
        // `NV_PFIFO_FB_TIMEOUT` (0x2a04, rnndb fifo 0xa04): GK104 reset value is
        // 0x800003ff and nouveau's `gk104_fifo_init_pbdmas` ends with
        // `nvkm_mask(0x2a04, 0xbfffffff, 0xbfffffff)` — bits 12..29 (timeout period) and
        // bit 30 set, bit 30 actually cleared by the mask. Our part still holds the reset
        // value 0x800003ff, so the firebus timeout runs at reset defaults. The PBDMA is
        // BLOCKED in the pushbuffer pipeline with no fault, so take the stock value.
        {
            self.note(0x4d58_0580, self.rd32(0x2a04));
            self.wr32(0x2a04, 0xbfff_ffff);
            self.note(0x4d58_0581, self.rd32(0x2a04));
        }
        Ok(self.userd_prealloc)
    }

    fn bind(&mut self, _gpu: u32, channel: u32, word: u32) -> NvStatus {
        self.note(0x4d58_00b0, channel);
        self.note(0x4d58_00b1, word);
        self.record_channel(channel);
        // The control word as the instance is written.  An enable issued while this is
        // still 0 lands on an unbound slot, and that is the one combination the poll
        // cannot distinguish from a dropped write.
        self.note(0x4d58_02a4, self.rd32(CCSR_BASE + 4 + 8 * u64::from(channel)));
        self.wr32(CCSR_BASE + 8 * u64::from(channel), word);
        // `0x252c` is the PFIFO bind-error register on gk104 (`gk104_fifo_intr_bind`,
        // low byte = BIND_NOT_UNBOUND 1 / SNOOP_WITHOUT_BAR1 2 / UNBIND_WHILE_RUNNING 3 /
        // INVALID_RUNLIST 5 / INVALID_CTX_TGT 6 / UNBIND_WHILE_PARKED 0xb) and `0x256c` the
        // context-switch error word.  Both latch regardless of `0x2140`, so they answer
        // "was this bind refused, and why" even with PFIFO interrupts masked.
        self.note(0x4d58_00a0, self.rd32(0x252c));
        self.note(0x4d58_00a1, self.rd32(0x256c));
        status::OK
    }

    fn enable(&mut self, _gpu: u32, channel: u32) -> NvStatus {
        self.note(0x4d58_00b2, channel);
        self.record_channel(channel);
        let reg = CCSR_BASE + 4 + 8 * u64::from(channel);
        let cur = self.rd32(reg);
        // Does the enable land?  A poll seconds later reads 0x1 from this slot, i.e.
        // without the 0x400 written below, so either the write is dropped (the slot is
        // not writable yet), the hardware reports the applied state in another bit, or
        // something clears the slot after this call.  Record the word read, the word
        // written and the immediate readback to separate those three.
        self.note(0x4d58_02a6, self.rd32(CCSR_BASE + 8 * u64::from(channel)));
        self.note(0x4d58_02a0, cur);
        self.note(0x4d58_02a1, cur | 0x400);
        if self.uses_mmu_v1() {
            // GM200: the enable is `_nv040207rm` (bit 10). `_nv027818rm` (FORCE_CTX_RELOAD,
            // bit 8) is not written here: declared deviation, its 580 call condition is
            // untraced. With it set, CE0/CE1 never loaded a CUDA channel (CCSR
            // ON_PBDMA_CTX_RELOAD, engine status 0); without it GR and CE channels run
            // (M40 2026-12-05: cuCtxCreate, memcpy and a kernel launch pass). The test
            // channel keeps it. Other Maxwell chips keep `_nv027818rm` until run.
            self.exec_legacy_mmio(legacy_fifo::ccsr_enable_set_mmio(channel, cur));
        } else if self.arch_mode.is_legacy_8b_runlist() && !self.arch_mode.is_pascal() {
            self.exec_legacy_mmio(legacy_fifo::ccsr_enable_mmio(channel, cur));
        } else {
            self.wr32(reg, cur | 0x400);
        }
        let _ = self.rd32(reg);
        // 0x401 read back here means the bit was accepted and something cleared it
        // later; 0x1 means the write never took effect.
        self.note(0x4d58_02a2, self.rd32(reg));
        self.note(0x4d58_02a7, self.rd32(CCSR_BASE + 8 * u64::from(channel)));
        self.note(0x4d58_00a2, self.rd32(0x252c));
        self.note(0x4d58_00a3, self.rd32(0x256c));
        status::OK
    }

    fn disable(&mut self, _gpu: u32, channel: u32) -> NvStatus {
        self.note(0x4d58_02a5, channel);
        let reg = CCSR_BASE + 4 + 8 * u64::from(channel);
        let cur = self.rd32(reg);
        if self.arch_mode.is_legacy_8b_runlist() {
            self.exec_legacy_mmio(legacy_fifo::ccsr_disable_mmio(channel, cur));
        } else {
            self.wr32(reg, cur | 0x800);
        }
        status::OK
    }

    fn channel_idle(&mut self, _gpu: u32, _channel: u32) {}

    fn unbind(&mut self, _gpu: u32, channel: u32) -> NvStatus {
        // An unbind after the enable would explain a slot that lost its 0x400.
        self.note(0x4d58_02a3, channel);
        if self.arch_mode.is_legacy_8b_runlist() {
            self.exec_legacy_mmio(legacy_fifo::ccsr_unbind_mmio(channel));
        } else {
            self.wr32(CCSR_BASE + 8 * u64::from(channel), 0);
        }
        if self.rd32(0x2100) != 0 {
            self.clear_pfifo_pbdma_intrs();
        }
        status::OK
    }

    fn channel_status(&mut self, _gpu: u32, channel: u32) -> u32 {
        self.rd32(CCSR_BASE + 4 + 8 * u64::from(channel))
    }

    fn bus_flush(&mut self, _gpu: u32) {
        self.flush_bus();
    }

    fn runlist_flush(&mut self, _gpu: u32) {
        let _ = self.rd32(0x2100);
    }

    fn runlist_wait(&mut self, _gpu: u32, runlist: u32) -> NvStatus {
        if (runlist as usize) >= MAX_RUNLISTS {
            return status::INVALID_ARGUMENT;
        }
        let rl = runlist as usize;
        if !self.runlist_pending[rl][0] && !self.runlist_pending[rl][1] {
            return status::OK;
        }
        let eng_rl_reg = 0x2284u64 + 8 * u64::from(runlist);
        let cleared =
            runlist_wait_loop(|| self.rd32(eng_rl_reg), || unsafe { nv_rs_os_busy_us(1) });
        if cleared {
            self.runlist_pending[rl] = [false; 2];
            status::OK
        } else {
            NvStatus(0x65)
        }
    }

    fn runlist_begin(&mut self, gpu: u32, runlist: u32) -> NvStatus {
        if (runlist as usize) >= MAX_RUNLISTS {
            return status::INVALID_ARGUMENT;
        }
        let rl = runlist as usize;
        if self.runlist_pending[rl][0] || self.runlist_pending[rl][1] {
            let eng_rl_reg = 0x2284u64 + 8 * u64::from(runlist);
            let v = self.rd32(eng_rl_reg);
            if v == u32::MAX || (v & (1 << 20)) != 0 {
                return NvStatus(0x65);
            }
            self.runlist_pending[rl] = [false; 2];
        }
        self.runlist_active = runlist;
        self.runlist_write_pos = 0;
        self.runlist_entries = 0;
        if self.scrub_ce.active && runlist == SCRUB_RUNLIST {
            if let Ok(words) =
                nv_rs_core::fifo::single_channel_runlist(nv_rs_core::fifo::RunlistChannel {
                    tsg: SCRUB_TSG,
                    channel: SCRUB_CHID,
                    runqueue: 0,
                    instance_address: self.scrub_ce.inst_vram,
                    instance_aperture: Aperture::Video,
                    userd_address: self.scrub_ce.userd_vram,
                    userd_aperture: Aperture::Video,
                    timeslice_scale: 3,
                    timeslice_timeout: 0x80,
                })
            {
                let _ = self.runlist_group(gpu, [words[0], words[1], words[2], words[3]]);
                let _ = self.runlist_channel(gpu, [words[4], words[5], words[6], words[7]]);
            }
        }
        let n = self.uvm_rl_entries[rl].len();
        for i in 0..n {
            let (tsg, ch, inst, userd) = self.uvm_rl_entries[rl].as_slice()[i];
            if let Ok(words) =
                nv_rs_core::fifo::single_channel_runlist(nv_rs_core::fifo::RunlistChannel {
                    tsg,
                    channel: ch,
                    runqueue: 0,
                    instance_address: inst,
                    instance_aperture: Aperture::Video,
                    userd_address: userd,
                    userd_aperture: Aperture::SystemCoherent,
                    timeslice_scale: 3,
                    timeslice_timeout: 0x80,
                })
            {
                let _ = self.runlist_group(gpu, [words[0], words[1], words[2], words[3]]);
                let _ = self.runlist_channel(gpu, [words[4], words[5], words[6], words[7]]);
            }
        }
        status::OK
    }

    fn runlist_prefix_entries(&self, _gpu: u32, _runlist: u32) -> usize {
        self.runlist_entries as usize
    }

    fn runlist_max_entries(&self, _gpu: u32) -> usize {
        if self.arch_mode.is_legacy_8b_runlist() {
            0x2_0000 / 8
        } else {
            0x2_0000 / 16
        }
    }

    fn runlist_group(&mut self, _gpu: u32, header: [u32; 4]) -> NvStatus {
        let entry_bytes = if self.arch_mode.is_legacy_8b_runlist() {
            8u32
        } else {
            16u32
        };
        if self.runlist_write_pos.saturating_add(entry_bytes) > 0x2_0000 {
            return status::INSUFFICIENT_RESOURCES;
        }
        let tsg_id = header[2] & 0xfff;
        // Maxwell & Pascal (`_nv040406rm`): 8-byte TSG header entry, encoded
        // (and range-checked) before any runlist or TSG bookkeeping changes.
        // `channel_image::runlist_header`: header[1] = length, header[0][19:16] = scale,
        // header[0][31:24] = timeout.
        let v1 = if self.arch_mode.is_legacy_8b_runlist() {
            let ts_scale = ((header[0] >> 16) & 0xf) as u8;
            let ts_timeout = ((header[0] >> 24) & 0xff) as u8;
            let words = if self.uses_mmu_v1() {
                // GM200: the length must fit the six-bit field; no masking.
                let Ok(tsg_len) = u8::try_from(header[1]) else {
                    return status::INVALID_ARGUMENT;
                };
                legacy_fifo::encode_runlist_tsg_gm200(tsg_id, tsg_len, ts_scale, ts_timeout)
            } else {
                let tsg_len = (header[1] & 0xff) as u8;
                if self.arch_mode.is_pascal() {
                    legacy_fifo::encode_pascal_runlist_tsg(tsg_id, tsg_len, ts_scale, ts_timeout)
                } else {
                    Some(legacy_fifo::encode_runlist_tsg_v1(
                        tsg_id, tsg_len, ts_scale, ts_timeout,
                    ))
                }
            };
            let Some(words) = words else {
                return status::INVALID_ARGUMENT;
            };
            Some(words)
        } else {
            None
        };
        let active_rl = self.runlist_active as u8;
        self.record_tsg(tsg_id, active_rl);
        let rl = self.runlist_active as usize;
        let buf = self.runlist_bufs[rl][usize::from(self.runlist_flip[rl])];
        let base = buf + u64::from(self.runlist_write_pos);
        if let Some(v1) = v1 {
            self.pramin_write32(base, v1[0]);
            self.pramin_write32(base + 4, v1[1]);
            self.runlist_write_pos += 8;
        } else {
            for (i, &w) in header.iter().enumerate() {
                self.pramin_write32(base + 4 * (i as u64), w);
            }
            self.runlist_write_pos += 16;
        }
        self.runlist_entries += 1;
        status::OK
    }

    fn runlist_channel(&mut self, _gpu: u32, entry: [u32; 4]) -> NvStatus {
        self.note(0x4d58_00b3, (self.runlist_active << 16) | (entry[2] & 0x0fff));
        let entry_bytes = if self.arch_mode.is_legacy_8b_runlist() {
            8u32
        } else {
            16u32
        };
        if self.runlist_write_pos.saturating_add(entry_bytes) > 0x2_0000 {
            return status::INSUFFICIENT_RESOURCES;
        }
        let rl = self.runlist_active as usize;
        let buf = self.runlist_bufs[rl][usize::from(self.runlist_flip[rl])];
        let base = buf + u64::from(self.runlist_write_pos);
        if self.arch_mode.is_legacy_8b_runlist() {
            // Maxwell & Pascal (`_nv040406rm`): 8-byte CHID runlist entry.
            // `fifo::single_channel_runlist`: CHID lives in entry[2][11:0].
            let v1 = if self.arch_mode.is_pascal() {
                let Some(words) = legacy_fifo::encode_pascal_runlist_channel(entry) else {
                    return status::INVALID_ARGUMENT;
                };
                words
            } else {
                // Maxwell (`gm107_runl_insert_chan`): the record carries the instance
                // address so the PBDMA can load the channel without a separate lookup.
                legacy_fifo::encode_runlist_channel_v1(entry)
            };
            self.note(0x4d58_00b5, v1[1]);
            self.pramin_write32(base, v1[0]);
            self.pramin_write32(base + 4, v1[1]);
            self.runlist_write_pos += 8;
        } else {
            for (i, &w) in entry.iter().enumerate() {
                self.pramin_write32(base + 4 * (i as u64), w);
            }
            self.runlist_write_pos += 16;
        }
        self.runlist_entries += 1;
        status::OK
    }

    fn runlist_submit(&mut self, _gpu: u32, runlist: u32) -> NvStatus {
        self.note(0x4d58_00b4, (runlist << 16) | self.runlist_entries.min(0xffff));
        let rl = runlist as usize;
        if rl >= MAX_RUNLISTS {
            return status::INVALID_ARGUMENT;
        }
        self.used_runlists |= 1u32 << rl;
        let idx = usize::from(self.runlist_flip[rl]);
        let buf = self.runlist_bufs[rl][idx];
        self.flush_bus();
        self.wr32(RUNLIST_BASE_REG, (buf >> 12) as u32);
        self.wr32(RUNLIST_SUBMIT_REG, (runlist << 20) | self.runlist_entries);
        // Did the submission latch?  `PENDING` (0x2284 bit 20) is the only observable that
        // separates "the PBDMA consumed this runlist" from "the submit was ignored".  The
        // wait below clears in every case, so it cannot answer that on its own.  `0x2200`
        // gate, `0x2630` runlist block mask and `0x2208` GR→PBDMA assignment are the three
        // writes that would make the hardware ignore a submission; `0x40100` is the PBDMA
        // GPFIFO/pushbuffer fault register, which this tree has never read.
        self.note(0x4d58_0530, self.rd32(RUNLIST_SUBMIT_REG));
        self.note(0x4d58_0531, self.rd32(0x2284 + 8 * u64::from(runlist)));
        self.note(0x4d58_0532, self.rd32(0x2a00));
        self.note(0x4d58_0533, self.rd32(0x2630));
        self.note(0x4d58_0534, self.rd32(0x2200));
        self.note(0x4d58_0535, self.rd32(0x2208));
        self.note(0x4d58_0536, self.rd32(0x40120));
        self.note(0x4d58_0537, self.rd32(0x40100));
        // `_nv028101rm` (slot +0x1e0): wait for NV_PFIFO_ENG_RUNLIST(rl) PENDING (bit 20) to
        // clear before returning, so subsequent CCSR unbind (`0x800000 + 8*ch = 0`) never races
        // with PFIFO runlist parsing and raises NV_PFIFO_INTR_0_BIND_ERROR (0x2100 bit 0).
        let eng_rl_reg = 0x2284u64 + 8 * u64::from(runlist);
        let mut cleared = false;
        for _ in 0..50_000 {
            let v = self.rd32(eng_rl_reg);
            if v == u32::MAX {
                break;
            }
            if v & (1 << 20) == 0 {
                cleared = true;
                break;
            }
            unsafe { nv_rs_os_busy_us(1) };
        }
        if cleared {
            self.runlist_pending[rl] = [false; 2];
        } else {
            self.runlist_pending[rl][idx] = true;
        }
        self.runlist_flip[rl] ^= 1;
        if cleared {
            status::OK
        } else {
            if self.arch_mode.is_pascal() {
                let pending = self.rd32(eng_rl_reg);
                unsafe {
                    nv_rs_bringup_note(self.pci, 0x4c47_00de, runlist);
                    nv_rs_bringup_note(self.pci, 0x4c47_00df, pending);
                }
            }
            NvStatus(0x65) // NV_ERR_TIMEOUT
        }
    }

    fn timeslice_fields(&mut self, _gpu: u32, microseconds: u64) -> Result<(u8, u8), NvStatus> {
        let mut timeout = microseconds.max(1);
        let mut scale = 0u8;
        while timeout > 0xff && scale < 15 {
            timeout >>= 1;
            scale += 1;
        }
        Ok((timeout.min(0xff) as u8, scale))
    }

    fn set_timeslice(
        &mut self,
        _gpu: u32,
        _runlist: Option<u32>,
        _group: u32,
        _microseconds: u64,
    ) -> NvStatus {
        status::OK
    }

    fn preempt_group(
        &mut self,
        _gpu: u32,
        group: u32,
        wait: bool,
        timeout_us: Option<u32>,
    ) -> NvStatus {
        // Video-engine runlists (NVDEC/NVENC/SEC2, runlists 1..=5) do not support hardware
        // TSG_PREEMPT (0x2634) without running decode/encode falcon firmware; writing
        // 0x2634 would leave bit 20 PENDING stuck and stall host PFIFO. Caller's empty
        // runlist submit and CCSR unbind cleanly retire the channel.
        // Note: GR0 (runlist 0) and LCEs CE2..CE8 (runlists 6..=12) MUST use real hardware
        // TSG_PREEMPT (0x2634).
        // GM200: runlists 4 and 5 are CE0/CE1 (PTOP), which take a real TSG preempt like
        // GR; skipping it left their contexts resident on the copy engines, and the next
        // process's CE channels stayed PENDING (M40 2026-12-05). Other Maxwell chips keep
        // the scheduler toggle for 1..=5 until run.
        if let Some(rl_u8) = self.tsg_runlist_of(group) {
            // Pascal routes CE by PTOP. A numeric runlist in 1..=5 can
            // belong to a copy engine and must use the hardware preempt.
            // GM200 keeps the scheduler toggle for its video runlists 1..=3
            // and preempts CE0/CE1 (runlists 4/5) in hardware.
            let sched_only = if self.arch_mode.is_pascal() {
                false
            } else if self.uses_mmu_v1() {
                matches!(rl_u8, 1..=3)
            } else {
                matches!(rl_u8, 1..=5)
            };
            if sched_only {
                let rl = rl_u8 as u32;
                let rl_bit = 1u32 << (rl & 31);
                let sched = self.rd32(SCHED_DISABLE_REG);
                self.wr32(SCHED_DISABLE_REG, sched | rl_bit);
                self.clear_pfifo_pbdma_intrs();
                self.wr32(SCHED_DISABLE_REG, sched & !rl_bit);
                self.flush_bus();
                return status::OK;
            }
        }
        self.wr32(TSG_PREEMPT_REG, 0x0100_0000 | (group & 0xfff));
        if wait {
            let st = preempt_wait_loop(
                timeout_us,
                || self.rd32(TSG_PREEMPT_REG),
                || unsafe { nv_rs_os_busy_us(1) },
            );
            self.flush_bus();
            return st;
        }
        status::OK
    }

    fn video_notify_begin(&mut self, _gpu: u32, _address: u64, _size: u64) -> NvStatus {
        status::OK
    }

    fn video_notify_write(
        &mut self,
        _gpu: u32,
        address: u64,
        offset: u64,
        bytes: &[u8],
    ) -> NvStatus {
        let mut i = 0usize;
        while i + 4 <= bytes.len() {
            let w = u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
            self.pramin_write32(address + offset + (i as u64), w);
            i += 4;
        }
        self.flush_bus();
        status::OK
    }

    fn video_notify_end(&mut self, _gpu: u32, _address: u64) {}

    fn video_object_alloc(
        &mut self,
        _gpu: u32,
        channel: u32,
        runlist: u32,
        instance: Instance,
        _class: u32,
    ) -> NvStatus {
        if !self.active || self.pci.is_null() {
            return status::OK;
        }
        // `_nv028382rm` -> `_nv019334rm` -> `_nv028292rm`:
        // 1. Disable & preempt the channel's runlist BEFORE allocating VRAM or modifying
        //    page tables / `NV_RAMIN_ENGINE_WFI_PTR_LO/HI` (0x210/0x214) / `NV_RAMFC_TARGET`
        //    (0xac |= 0x1_0000), so a bus-loss or preemption timeout never leaks `ctx_phys`
        //    or leaves orphaned page-table entries.
        let rl_bit = 1u32 << (runlist & 31);
        let sched = self.rd32(SCHED_DISABLE_REG);
        if sched == u32::MAX {
            return NvStatus(0x65); // NV_ERR_TIMEOUT
        }
        self.wr32(SCHED_DISABLE_REG, sched | rl_bit);
        self.wr32(RUNLIST_PREEMPT_REG, rl_bit);
        let mut preempted = false;
        for _ in 0..50_000 {
            let v = self.rd32(RUNLIST_PREEMPT_REG);
            if v == u32::MAX {
                break;
            }
            if (v & rl_bit) == 0 {
                preempted = true;
                break;
            }
            unsafe { nv_rs_os_busy_us(1) };
        }
        if !preempted {
            let cur_sched = self.rd32(SCHED_DISABLE_REG);
            if cur_sched != u32::MAX {
                self.wr32(SCHED_DISABLE_REG, cur_sched & !rl_bit);
                self.flush_bus();
            }
            return NvStatus(0x65); // NV_ERR_TIMEOUT
        }
        // 2. Allocate 4 KiB zeroed Falcon engine context buffer in VRAM and map into the
        //    channel's VA space (`PDE3` at instance + 0x200).
        let Some(ctx_phys) = self.alloc_vram(0x1000, 0x1000) else {
            let cur_sched = self.rd32(SCHED_DISABLE_REG);
            if cur_sched != u32::MAX {
                self.wr32(SCHED_DISABLE_REG, cur_sched & !rl_bit);
                self.flush_bus();
            }
            return status::NO_MEMORY;
        };
        self.pramin_zero(ctx_phys, 0x1000);
        let pdb_lo = self.pramin_read32(instance.address + 0x200);
        let pdb_hi = self.pramin_read32(instance.address + 0x204);
        let pde3 = u64::from(pdb_lo & !0xfff) | (u64::from(pdb_hi & 0xff) << 32);
        let (wfi_lo, wfi_hi) = if pde3 != 0 && (pdb_lo & 0x3) == 0 {
            let va = 0x7f_fff0_0000u64 + u64::from(channel & 0xfff) * 0x1000;
            if let Ok(pte4k) = self.walk_or_alloc_v2_pte4k_checked(pde3, va) {
                let pte_idx = (va >> 12) & 0x1ff;
                self.pramin_write64(pte4k + pte_idx * 8, ((ctx_phys >> 12) << 8) | 0x01);
                self.flush_bus();
                if self.flush_tlb(pde3) {
                    (((va as u32) & !0xfff) | 0x4, ((va >> 32) as u32) & 0xff)
                } else {
                    self.pramin_write64(pte4k + pte_idx * 8, 0);
                    ((ctx_phys as u32) & !0xfff, ((ctx_phys >> 32) as u32) & 0xff)
                }
            } else {
                ((ctx_phys as u32) & !0xfff, ((ctx_phys >> 32) as u32) & 0xff)
            }
        } else {
            ((ctx_phys as u32) & !0xfff, ((ctx_phys >> 32) as u32) & 0xff)
        };
        self.pramin_write32(instance.address + 0x210, wfi_lo);
        self.pramin_write32(instance.address + 0x214, wfi_hi);
        let ramfc_ac = self.pramin_read32(instance.address + 0xac);
        self.pramin_write32(instance.address + 0xac, ramfc_ac | 0x1_0000);
        self.flush_bus();
        self.wr32(SCHED_DISABLE_REG, sched & !rl_bit);
        self.flush_bus();
        status::OK
    }

    fn gr_object_alloc(&mut self, _gpu: u32, _object: &GrObject) -> NvStatus {
        status::OK
    }

    fn mmu_v1(&mut self, _gpu: u32) -> bool {
        self.uses_mmu_v1()
    }

    fn gr_object_free(&mut self, _gpu: u32, _object: &GrObject) {}

    fn gr_context_buffers(
        &mut self,
        _gpu: u32,
        _group: u32,
        buffers: &mut [ContextBuffer; CONTEXT_BUFFERS],
    ) -> Result<usize, NvStatus> {
        let count = self.gr_ctx_count.min(CONTEXT_BUFFERS);
        for (dst, src) in buffers.iter_mut().zip(self.gr_ctx_sizes.iter()).take(count) {
            *dst = *src;
        }
        Ok(count)
    }

    fn promote_ctx(
        &mut self,
        _gpu: u32,
        group: u32,
        _channel: u32,
        instance: Instance,
        entries: &[PromoteEntry],
    ) -> NvStatus {
        if self.uses_mmu_v1()
            && entries
                .iter()
                .any(|e| e.buffer_id == 0 && e.gpu_virt_addr != 0)
        {
            // Probe (2026-12-22): re-program bundle-CB regs with RUNTIME values.
            // Golden creation wrote them with the golden-space VA (0x4045000);
            // FECS load of the slot ctx may restore those (wrong-space) values
            // or clear them (poll reads base=0/size enable=0 at stall). Writing
            // the legacy-globals VA here tests whether FE bundle fetch then works.
            {
                use nv_rs_core::gpu::gr_golden::Io as _;
                let base = (LEGACY_GLOBALS_VA >> 8) as u32;
                let _ = <Self as nv_rs_core::gpu::gr_golden::Io>::write32(self, 0x40_8004, base);
                let _ = <Self as nv_rs_core::gpu::gr_golden::Io>::write32(self, 0x40_8008, 0x8000_0030);
                let _ = <Self as nv_rs_core::gpu::gr_golden::Io>::write32(self, 0x41_8e24, base);
                let _ = <Self as nv_rs_core::gpu::gr_golden::Io>::write32(self, 0x41_8e28, 0x8000_0030);
                self.note(0x4d58_01d0, base);
            }
            // Maxwell: the group's main context is a golden copy; point its header at the
            // shared patch list (`_nv033190rm` header words, as the test channel).
            let ctx = self
                .tsg_gr_ctxs
                .iter()
                .find(|s| s.active && s.group_id == group)
                .map(|s| s.vram);
            if let (Some(ctx), (_, count)) = (ctx, self.legacy_patch) {
                if count != 0 {
                    self.write_patch_header(ctx);
                }
                unsafe { nv_rs_bringup_note(self.pci, 0x4d58_0010, (ctx >> 12) as u32) };
            }
            // Probe 7 (2026-12-22): probe6 full-size scan; live restore source is deeper.
            // GOLDEN-space VAs (bundle 0x40450, pagepool 0x40650, attrib page
            // 0x406d); FECS load restores them over the patch list, and golden
            // VAs are unmapped in the runtime PDB. Dump the save area
            // (0x904..) then rewrite golden base words to runtime VAs.
            // Notes: 0x4d58_0d00+i = ctx+0x8f0+4i dump; 0d20/21/22 = rewrite counts.
            // Probe50 (2026-12-23): slot-vs-template full-image compare at
            // promote (CE/PRAMIN copy integrity). Header words excluded.
            // Notes: 0x4d58_0cb0 = mismatch count, 0cb1 = first offset,
            // 0cb2 = slot word, 0cb3 = template word.
            {
                use core::sync::atomic::{AtomicU32, Ordering};
                static COMPARES: AtomicU32 = AtomicU32::new(0);
                if COMPARES.fetch_add(1, Ordering::Relaxed) < 2 {
                    if let Some(slot) = self
                        .tsg_gr_ctxs
                        .iter()
                        .find(|s| s.active && s.group_id == group)
                        .map(|s| s.vram)
                    {
                        let size = self.gr_ctx_sizes[0].size;
                        let skip = |off: u64| {
                            matches!(off, 0x10 | 0x14 | 0x18 | 0x1c | 0x20 | 0x28 | 0x2c | 0xf4 | 0xf8)
                        };
                        let mut count = 0u32;
                        let mut first_off = 0xffff_ffffu32;
                        let mut first_slot = 0u32;
                        let mut first_tmpl = 0u32;
                        let mut off = 0u64;
                        while off + 4 <= size {
                            if !skip(off) {
                                let a = self.pramin_read32(slot + off);
                                let b = self.pramin_read32(self.gr_ctx_vram + off);
                                if a != b {
                                    count += 1;
                                    if first_off == 0xffff_ffff {
                                        first_off = off as u32;
                                        first_slot = a;
                                        first_tmpl = b;
                                    }
                                }
                            }
                            off += 4;
                        }
                        self.note(0x4d58_0cb0, count);
                        self.note(0x4d58_0cb1, first_off);
                        self.note(0x4d58_0cb2, first_slot);
                        self.note(0x4d58_0cb3, first_tmpl);
                    }
                }
            }
            // Probe61: re-enable probe7 rewrite (disabled since probe35; only
            // ever tested while main_va was unmapped). GPCCS load may fetch
            // CBs via image descriptors (golden VAs, unmapped in libcuda PDB)
            // before patch application => load error (WFI lo rewritten 0xd).
            if let Some(ctx) = self
                .tsg_gr_ctxs
                .iter()
                .find(|s| s.active && s.group_id == group)
                .map(|s| s.vram)
            {
                for i in 0..32u32 {
                    let w = self.pramin_read32(ctx + 0x8f0 + 4 * u64::from(i));
                    self.note(0x4d58_0d00 + i, w);
                }
                let (bva, pva, ava) = (self.legacy_globals[0].0, self.legacy_globals[1].0, self.legacy_globals[2].0);
                let (rb, rp, ra) = ((bva >> 8) as u32, (pva >> 8) as u32, ((ava >> 12) as u32) & 0x0fff_ffff);
                let (mut nb, mut np, mut na, mut na2, mut na3) = (0u32, 0u32, 0u32, 0u32, 0u32);
                let end = self.gr_ctx_sizes[0].size.min(0x8_0000);
                let mut off = 0x800u64;
                while off + 4 <= end {
                    let w = self.pramin_read32(ctx + off);
                    let new = match w {
                        0x0004_0450 => { nb += 1; Some(rb) }
                        0x0004_0650 => { np += 1; Some(rp) }
                        0x8000_406d => { na += 1; Some(0x8000_0000 | ra) }
                        0x1000_406d => { na += 1; Some(0x1000_0000 | ra) }
                        0x0000_406d => { na2 += 1; Some(ra) }
                        0x0004_06d0 => { na3 += 1; Some((ava >> 8) as u32) }
                        _ => None,
                    };
                    if let Some(v) = new {
                        self.pramin_write32(ctx + off, v);
                    }
                    off += 4;
                }
                self.flush_bus();
                self.note(0x4d58_0d20, nb);
                self.note(0x4d58_0d21, np);
                self.note(0x4d58_0d22, na);
                self.note(0x4d58_0d23, na2);
                self.note(0x4d58_0d24, na3);
                // Probe 8 (2026-12-22): walk PDE960 -> big/small PTE[0]; compare
                // against slot phys (ctx) and template phys (gr_ctx_vram).
                // Notes 0x4d58_0e00..07: big_tab, big_phys, small_tab, small_phys, slot, template (>>12), bigpte_lo, smallpte_lo.
                {
                    let w200 = self.pramin_read32(instance.address + 0x200);
                    let w204 = self.pramin_read32(instance.address + 0x204);
                    let pdb = u64::from(w200 & 0xffff_f000) | (u64::from(w204 & 0xff) << 32);
                    let pde_lo = self.pramin_read32(pdb + 8 * 960);
                    let pde_hi = self.pramin_read32(pdb + 8 * 960 + 4);
                    let pde = (u64::from(pde_hi) << 32) | u64::from(pde_lo);
                    let big_tab = ((pde >> 4) & 0x01ff_ffff) << 12;
                    let small_tab = ((pde >> 36) & 0x01ff_ffff) << 12;
                    let de_phys = |tab: u64| -> (u64, u32) {
                        let lo = self.pramin_read32(tab);
                        let hi = self.pramin_read32(tab + 4);
                        let pte = (u64::from(hi) << 32) | u64::from(lo);
                        (((pte >> 4) & 0x01ff_ffff) << 12, lo)
                    };
                    let (big_phys, bp_lo) = de_phys(big_tab);
                    let (small_phys, sp_lo) = de_phys(small_tab);
                    self.note(0x4d58_0e00, (big_tab >> 12) as u32);
                    self.note(0x4d58_0e01, (big_phys >> 12) as u32);
                    self.note(0x4d58_0e02, (small_tab >> 12) as u32);
                    self.note(0x4d58_0e03, (small_phys >> 12) as u32);
                    self.note(0x4d58_0e04, (ctx >> 12) as u32);
                    self.note(0x4d58_0e05, (self.gr_ctx_vram >> 12) as u32);
                    self.note(0x4d58_0e06, bp_lo);
                    self.note(0x4d58_0e07, sp_lo);
                }
            }
            // Probe 10 (2026-12-22): dump slot + template ctx header words
            // 0x00..0x100 (priv ctl +0x8, priv access map +0xa0..0xa8) and the
            // shared patch list, once per boot. Notes 0x4d58_1000+i slot header
            // word i, 0x1100+i template word i, 0x1200+2i patch entry i reg,
            // 0x1201+2i its value.
            {
                use core::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
                static HEADER_DUMPED: AtomicBool = AtomicBool::new(false);
                if !HEADER_DUMPED.swap(true, AtomicOrdering::Relaxed) {
                    if let Some(ctx) = self
                        .tsg_gr_ctxs
                        .iter()
                        .find(|s| s.active && s.group_id == group)
                        .map(|s| s.vram)
                    {
                        for i in 0..64u32 {
                            let w = self.pramin_read32(ctx + 4 * u64::from(i));
                            self.note(0x4d58_1000 + i, w);
                        }
                    }
                    if self.gr_ctx_vram != 0 {
                        for i in 0..64u32 {
                            let w = self.pramin_read32(self.gr_ctx_vram + 4 * u64::from(i));
                            self.note(0x4d58_1100 + i, w);
                        }
                    }
                    let (patch, count) = self.legacy_patch;
                    if patch != 0 {
                        for i in 0..count {
                            let reg = self.pramin_read32(patch + 8 * u64::from(i));
                            let val = self.pramin_read32(patch + 8 * u64::from(i) + 4);
                            self.note(0x4d58_1200 + 2 * i, reg);
                            self.note(0x4d58_1201 + 2 * i, val);
                        }
                    }
                }
            }
            let main_entry = entries.iter().find(|e| e.buffer_id == 0);
            let main_va = main_entry.map_or(0, |e| e.gpu_virt_addr);
            unsafe {
                nv_rs_bringup_note(self.pci, 0x4d58_0011, (instance.address >> 12) as u32);
                nv_rs_bringup_note(self.pci, 0x4d58_0012, group);
                nv_rs_bringup_note(self.pci, 0x4d58_0013, (main_va >> 12) as u32);
                // Bring-up probe: every promote entry (phys/va lo/hi packed, size, attr).
                for (i, e) in entries.iter().enumerate() {
                    let base = 0x4d58_0020 + (i as u32) * 6;
                    nv_rs_bringup_note(self.pci, base, e.gpu_phys_addr as u32);
                    nv_rs_bringup_note(self.pci, base + 1, (e.gpu_phys_addr >> 32) as u32);
                    nv_rs_bringup_note(self.pci, base + 2, e.gpu_virt_addr as u32);
                    nv_rs_bringup_note(self.pci, base + 3, e.size as u32);
                    nv_rs_bringup_note(self.pci, base + 4, e.phys_attr);
                    nv_rs_bringup_note(self.pci, base + 5, u32::from(e.buffer_id));
                }
            }
            // The FE/GPCCS load the main context through its VA in this channel's
            // PDB (WFI_PTR below): map that VA to the group slot ctx (or the phys
            // libcuda named) so the load does not walk an unmapped PDE.
            if main_va != 0 {
                if let Some(ctx) = self
                    .tsg_gr_ctxs
                    .iter()
                    .find(|s| s.active && s.group_id == group)
                    .map(|s| s.vram)
                {
                    let entry_phys = main_entry.map_or(0, |e| e.gpu_phys_addr);
                    let entry_size = main_entry.map_or(0, |e| e.size);
                    let phys = if entry_phys != 0 { entry_phys } else { ctx };
                    let size = if entry_size != 0 {
                        entry_size
                    } else {
                        self.gr_ctx_sizes[0].size
                    };
                    let w200 = self.pramin_read32(instance.address + 0x200);
                    let w204 = self.pramin_read32(instance.address + 0x204);
                    let pdb_phys =
                        u64::from(w200 & 0xffff_f000) | (u64::from(w204 & 0xff) << 32);
                    if pdb_phys != 0 && size != 0 {
                        let slot60 = pdb_phys + 8 * u64::from((main_va >> 26) & 0x3fff);
                        PDE960_WATCH.store(slot60, Ordering::Relaxed);
                        MAIN_VA_WATCH.store(main_va, Ordering::Relaxed);
                        CTX_PHYS_WATCH.store(phys, Ordering::Relaxed);
                        CTX_SIZE_WATCH.store(size, Ordering::Relaxed);
                        self.note(0x4d58_0018, self.pramin_read32(slot60));
                        self.note(0x4d58_0019, self.pramin_read32(slot60 + 4));
                        // Probe 9 (2026-12-22): restore the main_va mapping removed by
                        // the retain experiment (74bcea61); probe8 shows both PTEs empty.
                        // Probe45: PDE960 big PTE[0] before mapping (notes 0ca0-2), after (0ca3-5).
                        {
                            let pde_lo = self.pramin_read32(pdb_phys + 8 * 960);
                            let pde_hi = self.pramin_read32(pdb_phys + 8 * 960 + 4);
                            let raw = (u64::from(pde_hi) << 32) | u64::from(pde_lo);
                            let big_tab = ((raw >> 4) & 0x01ff_ffff) << 12;
                            self.note(0x4d58_0ca0, (big_tab >> 12) as u32);
                            let bidx = ((main_va >> 16) & 0x3ff) * 8;
                            self.note(0x4d58_0ca1, self.pramin_read32(big_tab + bidx));
                            self.note(0x4d58_0ca2, self.pramin_read32(big_tab + bidx + 4));
                        }
                        let res = self.uvm_map_range(pdb_phys, pdb_phys, main_va, phys, size, true);
                        self.note(0x4d58_0017, u32::from(res.is_some()));
                        {
                            let pde_lo = self.pramin_read32(pdb_phys + 8 * 960);
                            let pde_hi = self.pramin_read32(pdb_phys + 8 * 960 + 4);
                            let raw = (u64::from(pde_hi) << 32) | u64::from(pde_lo);
                            let big_tab = ((raw >> 4) & 0x01ff_ffff) << 12;
                            self.note(0x4d58_0ca3, (big_tab >> 12) as u32);
                            let bidx = ((main_va >> 16) & 0x3ff) * 8;
                            self.note(0x4d58_0ca4, self.pramin_read32(big_tab + bidx));
                            self.note(0x4d58_0ca5, self.pramin_read32(big_tab + bidx + 4));
                        }
                        self.note(0x4d58_001b, self.pramin_read32(slot60));
                        self.note(0x4d58_001c, self.pramin_read32(slot60 + 4));
                    }
                    unsafe {
                        nv_rs_bringup_note(self.pci, 0x4d58_0014, (phys >> 12) as u32);
                        nv_rs_bringup_note(self.pci, 0x4d58_0015, size as u32);
                        nv_rs_bringup_note(self.pci, 0x4d58_0016, (pdb_phys >> 12) as u32);
                    }
                }
            }
        }
        for entry in entries {
            if entry.buffer_id == 0 && entry.gpu_virt_addr != 0 {
                // Commit NV_RAMIN_ENGINE_WFI_PTR_LO/HI (0x210/0x214): `_nv027693rm`
                // writes `(va & !0xfff) | 4` (VIRTUAL=4, VID_MEM=0) and `(va >> 32) & 0xff`,
                // and `_nv028292rm` sets RAMFC +0xac bit 16 (matching `_nv019334rm`).
                let va = entry.gpu_virt_addr;
                let lo = ((va as u32) & !0xfff) | 0x4;
                let hi = ((va >> 32) as u32) & 0xff;
                self.pramin_write32(instance.address + 0x210, lo);
                self.pramin_write32(instance.address + 0x214, hi);
                // RAMFC +0xac bit 16 is set on Pascal+ only; on Maxwell MMU v1 the word
                // at +0xac belongs to the v1 RAMFC layout and the bit must stay clear
                // (pr1623 GM200 pass, approach MIT).
                if !self.uses_mmu_v1() {
                    let ramfc_ac = self.pramin_read32(instance.address + 0xac);
                    self.pramin_write32(instance.address + 0xac, ramfc_ac | 0x1_0000);
                }
                self.flush_bus();
            }
        }
        // Probe20 (2026-12-22): replay the aliased compute method-init list
        // (graphics region-7 entries with class 0xb197 -> 0xb1c0) NOW, at
        // promote/bind, before libcuda can ring the GP_PUT doorbell. The
        // test channel replays after ctx load, before its doorbell; the
        // poll-path replay (probe19, bd1=1333 at poll>=10) fires ~10s after
        // the FE has wedged on SET_OBJECT and does not unwedge it. Notes:
        // 0x4d58_0bd5 = entries replayed, 0x4d58_0bd6 = FE_METHOD_ADDR after.
        {
            use nv_rs_core::gpu::gr_golden::Io as _;
            let len = ALIAS_LEN.load(Ordering::Relaxed) as usize;
            // Probe35: disabled together with probe7 rewrite (see above).
            if false && len > 0 && len <= 0x2b00 {
                // SAFETY: module-lifetime static, single-writer at creation.
                let list = unsafe {
                    core::slice::from_raw_parts(ptr::addr_of!(ALIAS_LIST).cast::<u8>(), len)
                };
                let mut last_data = 0u32;
                let mut first = true;
                let mut count = 0u32;
                for chunk in list[..len].as_chunks::<8>().0 {
                    let addr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    let data = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                    if first || data != last_data {
                        let _ = <Self as nv_rs_core::gpu::gr_golden::Io>::write32(
                            self,
                            nv_rs_core::gpu::gr_golden::FE_METHOD_DATA,
                            data,
                        );
                        last_data = data;
                        first = false;
                    }
                    let _ = <Self as nv_rs_core::gpu::gr_golden::Io>::write32(
                        self,
                        nv_rs_core::gpu::gr_golden::FE_METHOD_ADDR,
                        addr | 0x8000_0000,
                    );
                    count += 1;
                }
                self.flush_bus();
                self.note(0x4d58_0bd5, count);
                let after = <Self as nv_rs_core::gpu::gr_golden::Io>::read32(
                    self,
                    nv_rs_core::gpu::gr_golden::FE_METHOD_ADDR,
                );
                self.note(0x4d58_0bd6, after);
            }
        }
        // Probe48 (2026-12-23): full instance-word dump vs test constants
        // (extends probe34). Notes 0x4d58_0c90+i = inst+off[i] for the list
        // below (pre-fix values; limit widen below kept).
        {
            for (i, off) in [
                0x00u64, 0x04, 0x08, 0x0c, 0x10, 0x14, 0x30, 0x48, 0x4c, 0x84, 0x94, 0x9c,
                0xac, 0xe4, 0xe8, 0xf4, 0xf8, 0xfc, 0x200, 0x204, 0x208, 0x20c, 0x210,
                0x214, 0x218, 0x220, 0x224, 0x2a0, 0x2a4,
            ]
            .iter()
            .enumerate()
            {
                let w = self.pramin_read32(instance.address + off);
                self.note(0x4d58_0c90 + i as u32, w);
            }
            let lo = self.pramin_read32(instance.address + 0x208);
            let hi = self.pramin_read32(instance.address + 0x20c);
            let limit64 = (u64::from(hi) << 32) | u64::from(lo);
            if limit64 < 0x2_0000_0000 {
                self.pramin_write32(instance.address + 0x208, 0xffff_ffff);
                self.pramin_write32(instance.address + 0x20c, 0xff);
                self.flush_bus();
            }
        }
        status::OK
    }

    fn evict_ctx(&mut self, gpu: u32, group: u32, channel: u32, instance: Instance) -> NvStatus {
        // Disable channel and preempt its TSG BEFORE clearing NV_RAMIN_ENGINE_WFI_PTR
        // (instance + 0x210/0x214), so FECS cleanly saves/unloads any resident GR context
        // instead of faulting with NV_PGRAPH_INTR_FECS_ERROR (0x80000) on later preemption.
        let _ = self.disable(gpu, channel);
        let _ = self.preempt_group(gpu, group, true, None);
        self.flush_bus();
        self.pramin_write32(instance.address + 0x210, 0x4);
        self.pramin_write32(instance.address + 0x214, 0);
        self.flush_bus();
        status::OK
    }

    fn scrub_video_memory(
        &mut self,
        _gpu: u32,
        offset: u64,
        bytes: u64,
        runlists: &dyn RunlistOwner,
    ) -> NvStatus {
        if !self.active || bytes == 0 || !matches!(self.arch_mode, EngineArchMode::VoltaGv100) {
            return status::OK;
        }
        match self.scrub_ce_memset_zero(offset, bytes, runlists) {
            ScrubCeOutcome::Done => status::OK,
            ScrubCeOutcome::RetirePending => NvStatus(0x65), // NV_ERR_TIMEOUT: CE work may still be in flight
            ScrubCeOutcome::Unavailable => {
                if bytes <= 0x1_0000 {
                    self.pramin_zero(offset, bytes);
                    self.flush_bus();
                    status::OK
                } else {
                    NvStatus(0x65) // NV_ERR_TIMEOUT
                }
            }
        }
    }
}

/// Freed-block slots of the internal VRAM arena (`LiveEngine::vram_free`).
pub const VRAM_FREE_SLOTS: usize = 512;

/// Maximum number of concurrently active live GPUs supported by `LiveEnginePool`.
pub const MAX_LIVE_GPUS: usize = 8;

/// Multi-GPU dispatcher routing `rmapi::channel::Engine` calls by `gpu_id` to per-GPU
/// `LiveEngine` instances.
pub struct LiveEnginePool {
    engines: [LiveEngine; MAX_LIVE_GPUS],
}

impl LiveEnginePool {
    pub const fn new() -> Self {
        Self {
            engines: [const { LiveEngine::new() }; MAX_LIVE_GPUS],
        }
    }

    pub fn by_gpu(&self, gpu_id: u32) -> Option<&LiveEngine> {
        self.engines.iter().find(|e| e.active && e.gpu_id == gpu_id)
    }

    pub fn by_gpu_mut(&mut self, gpu_id: u32) -> Option<&mut LiveEngine> {
        self.engines
            .iter_mut()
            .find(|e| e.active && e.gpu_id == gpu_id)
    }

    /// Notes one word on every live engine, for diagnostics raised where only the client (not the
    /// GPU) is known: the bring-up harness runs one legacy GPU, so duplicate lines are harmless.
    pub fn note_live(&mut self, code: u32, value: u32) {
        for eng in self.engines.iter_mut() {
            if eng.active && !eng.pci.is_null() {
                eng.note(code, value);
            }
        }
    }

    pub fn any_fault_buffer_enabled(&self) -> bool {
        self.engines
            .iter()
            .any(|e| e.active && e.fault_ring.enabled)
    }

    pub fn service_all_replayable_faults(
        &mut self,
        mapper: &mut impl FaultPageMapper,
    ) -> Option<(ServiceSummary, u32)> {
        let mut total = ServiceSummary {
            raw_fetched: 0,
            coalesced_count: 0,
            pages_mapped: 0,
            already_mapped: 0,
            cancelled: 0,
            replay_issued: ReplayType::None,
            first_cancelled: None,
        };
        let mut cancelled_gpu_id = 0u32;
        let mut any = false;
        for eng in self.engines.iter_mut() {
            if eng.active && eng.fault_ring.enabled {
                if let Some(s) = eng.service_replayable_faults(mapper) {
                    any = true;
                    total.raw_fetched = total.raw_fetched.saturating_add(s.raw_fetched);
                    total.coalesced_count = total.coalesced_count.saturating_add(s.coalesced_count);
                    total.pages_mapped = total.pages_mapped.saturating_add(s.pages_mapped);
                    total.already_mapped = total.already_mapped.saturating_add(s.already_mapped);
                    total.cancelled = total.cancelled.saturating_add(s.cancelled);
                    if s.replay_issued != ReplayType::None {
                        total.replay_issued = s.replay_issued;
                    }
                    if total.first_cancelled.is_none() && s.first_cancelled.is_some() {
                        total.first_cancelled = s.first_cancelled;
                        cancelled_gpu_id = eng.gpu_id;
                    }
                }
            }
        }
        any.then_some((total, cancelled_gpu_id))
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub fn activate(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        main_ctx_size: u64,
        bar1_base: u64,
        bar1_bytes: u64,
        vram_usable: u64,
        golden: &nv_rs_core::gpu::gr_golden::GoldenRegions<'_>,
        runlists: &dyn RunlistOwner,
    ) {
        if self
            .engines
            .iter()
            .any(|e| e.gpu_id == gpu_id && !e.active && e.has_pascal_userd_bar1())
        {
            return;
        }
        let slot = self
            .engines
            .iter()
            .position(|e| e.active && e.gpu_id == gpu_id)
            .or_else(|| {
                self.engines
                    .iter()
                    .position(|e| !e.active && !e.has_pascal_userd_bar1())
            });
        if let Some(idx) = slot {
            self.engines[idx].activate(
                gpu_id,
                pci,
                main_ctx_size,
                bar1_base,
                bar1_bytes,
                vram_usable,
                golden,
                runlists,
            );
        }
    }

    #[inline(never)]
    pub fn activate_legacy(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        profile: &'static LegacyChipProfile,
        main_ctx_size: u64,
        vram_bytes: u64,
        vram_probed: bool,
        golden: LegacyGolden<'_>,
    ) -> Result<(), i32> {
        if self.by_gpu(gpu_id).is_some() {
            return Ok(());
        }
        // A failed retirement retains the binding and GPU identity, but no
        // PCI pointer. Retry only on a fresh lease and after a read-only
        // check that the old BAR1 registers have already been restored.
        if let Some(engine) = self
            .engines
            .iter_mut()
            .find(|e| e.gpu_id == gpu_id && e.has_pascal_userd_bar1())
        {
            engine.pci = pci;
            let restored =
                engine.pascal_userd_registers_restored() && engine.flush_pascal_bar1().is_ok();
            engine.pci = core::ptr::null_mut();
            if !restored {
                return Err(-16);
            }
            engine.pascal_userd_bar1 = None;
            engine.gpu_id = 0;
        }
        let engine = self
            .engines
            .iter_mut()
            .find(|e| !e.active && !e.has_pascal_userd_bar1())
            .ok_or(-28)?;
        engine.activate_legacy(
            gpu_id,
            pci,
            profile,
            main_ctx_size,
            vram_bytes,
            vram_probed,
            golden,
        )
    }

    /// Runs one dynamic PMU thermal/fan/power/P-state control tick across all active GPUs.
    #[allow(dead_code)]
    #[inline(never)]
    pub fn pmu_control_tick_all(&mut self) {
        for eng in self.engines.iter_mut() {
            if eng.active && !eng.pci.is_null() {
                let _ = eng.pmu_control_tick();
            }
        }
    }

    /// Handles live PMU & MIG subdevice controls (`0x20802609`, `0x20802620`, `0x20802608`,
    /// `0x20802607`, `0x20803801`) on an active `LiveEngine`.
    /// Returns `Some(NvStatus)` if handled by the live engine, or `None` to fall through.
    #[inline(never)]
    pub fn handle_pmu_mig_control(
        &mut self,
        gpu_id: u32,
        cmd: u32,
        params: &mut [u8],
    ) -> Option<NvStatus> {
        let eng = if gpu_id != 0 {
            self.by_gpu_mut(gpu_id)?
        } else {
            self.engines.iter_mut().find(|e| e.active)?
        };
        let _ = legacy_hal::chip::profile_for_chip; // keep legacy_hal import cleanly used
        match cmd {
            // NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_STATUS (`_nv058605rm`, 0x38 bytes)
            0x2080_2609 if params.len() >= 0x38 => {
                let _ = eng.pmu_control_tick();
                let mut buf = [0u8; 0x38];
                let st = eng.pmu_get_power_status(&mut buf);
                if st == NvStatus::OK {
                    for (i, &b) in buf.iter().enumerate() {
                        params[i] = core::hint::black_box(b);
                    }
                }
                Some(st)
            }
            // NV2080_CTRL_CMD_PMGR_PWR_POLICY_SET_CONTROL (`_nv058606rm`, 0x38 bytes)
            0x2080_2620 if params.len() >= 0x38 => {
                let mut buf = [0u8; 0x38];
                for (i, slot) in buf.iter_mut().enumerate() {
                    *slot = core::hint::black_box(params[i]);
                }
                Some(eng.pmu_apply_power_control(&buf))
            }
            // NV2080_CTRL_CMD_THERMAL_COOLER_GET_MODE (`_nv058570rm`)
            0x2080_2608 if !params.is_empty() => {
                let _ = eng.pmu_control_tick();
                params[0] = eng.pmu_get_fan_mode();
                Some(NvStatus::OK)
            }
            // NV2080_CTRL_CMD_CLK_VALIDATE_DOMAIN (`_nv058684rm`)
            0x2080_2607 if params.len() >= 4 => {
                let dom = u32::from_le_bytes([params[0], params[1], params[2], params[3]]);
                Some(eng.pmu_validate_clock_domain(dom))
            }
            // NV2080_CTRL_CMD_GPU_GET_MIG_MODE / KMIGMGR active query (`_nv041838rm`, 4 bytes)
            // Must NOT hijack 1928-byte `NV2080_CTRL_CMD_GRMGR_GET_GR_FS_INFO` (`_nv057954rm`).
            0x2080_3801 if params.len() == 4 => {
                let flags = u32::from(eng.mig_mgr.is_mig_active())
                    | (u32::from(eng.mig_mgr.hw_supported) << 1);
                let b = flags.to_le_bytes();
                params[0] = b[0];
                params[1] = b[1];
                params[2] = b[2];
                params[3] = b[3];
                Some(NvStatus::OK)
            }
            _ => None,
        }
    }

    #[inline(never)]
    pub fn deactivate_gpu(&mut self, gpu_id: u32) {
        for eng in self.engines.iter_mut() {
            if eng.active && eng.gpu_id != gpu_id {
                for link in eng.nvlink_links.iter_mut() {
                    if link.remote_gpu_id == gpu_id {
                        link.active = false;
                        link.remote_gpu_id = 0;
                        link.remote_link = 0;
                    }
                }
            }
        }
        for eng in self.engines.iter_mut() {
            if eng.gpu_id == gpu_id && (eng.active || !eng.pci.is_null()) {
                eng.deactivate();
            }
        }
    }

    /// Marks `gpu_id` as MINION-ready and automatically discovers & trains all GV100
    /// NVLink 2.0 peer links across all currently active `nvlink_ready` GPUs.
    #[inline(never)]
    pub fn set_nvlink_ready_and_train(&mut self, gpu_id: u32, runlists: &dyn RunlistOwner) {
        use nv_rs_core::gpu::nvlink_gv100 as nvl;
        if let Some(eng) = self.by_gpu_mut(gpu_id) {
            eng.nvlink_ready = true;
        } else {
            return;
        }
        let ready_count = self
            .engines
            .iter()
            .filter(|e| e.active && e.nvlink_ready)
            .count();
        if ready_count < 2 {
            return;
        }

        // 1a. Exact GV100 `_nv038279rm` (`ioctrlSetupLinkPlls_GV100`) + `nvlink_initialize.c` order —
        //     run ONCE per GPU (`!eng.nvlink_phy_init_done`) so probing later GPUs never re-sends
        //     INITPLL/INITPHY to already-initialized PLL pairs or links waiting in HWCFG/ACTIVE:
        //     - Step 0: INITRXTERM (0x05) on links in INIT (enables RX termination for peer RX_DET).
        //     - Step 1 (`_nv047367rm`): INITPLL (0x20, 25.78125 Gbps) ONLY on PLL master links (0, 2, 4)
        //       when neither master nor slave is already in SWCFG/ACTIVE.
        //     - Step 2 (`_nv037939rm`): IOCTRL+0x800 |= 0x40.
        //     - Step 3 (`_nv038543rm` -> `_nv021147rm`): GV100 TX clock switch to PLL via
        //       `0x132410 |= 0x1000`, `0x22424 = (rd & 0xffffc3f8) | 0x1c17`,
        //       `0x132420 + link*0x10 &= !1`, poll `(0x132424 + link*0x10) & 0x20 == 0`.
        //     - Step 4: INITPHY (1) on links still in INIT (0).
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready && !eng.nvlink_phy_init_done) {
                continue;
            }
            for link in 0..6u8 {
                if nvl::link_state(eng, link) == nvl::LINK_STATE_INIT {
                    let _ = nvl::send_dlcmd(eng, link, nvl::DLCMD_INITRXTERM, |us| unsafe {
                        nv_rs_os_busy_us(us);
                    });
                }
            }
            for &master in &nvl::GV100_PLL_MASTER_LINKS {
                let slave = master + 1;
                let st_m = nvl::link_state(eng, master);
                let st_s = nvl::link_state(eng, slave);
                let pll_in_use = st_m == nvl::LINK_STATE_SWCFG
                    || st_m == nvl::LINK_STATE_ACTIVE
                    || st_s == nvl::LINK_STATE_SWCFG
                    || st_s == nvl::LINK_STATE_ACTIVE;
                if !pll_in_use {
                    let _ = nvl::send_dlcmd(eng, master, nvl::DLCMD_INITPLL, |us| unsafe {
                        nv_rs_os_busy_us(us);
                    });
                }
            }
            // `_nv037939rm`: IOCTRL+0x800 |= 0x40 between INITPLL and clk switch.
            nvl::enable_ioctrl_pll_clk(eng);
            // `_nv038543rm` -> `_nv021147rm`: GV100 NVLink TX clock switch to PLL.
            nvl::enable_nvlink_refclk(eng, |us| unsafe {
                nv_rs_os_busy_us(us);
            });
        }
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready && !eng.nvlink_phy_init_done) {
                continue;
            }
            for link in 0..6u8 {
                if nvl::link_state(eng, link) == nvl::LINK_STATE_INIT {
                    let _ = nvl::send_dlcmd(eng, link, nvl::DLCMD_INITPHY, |us| unsafe {
                        nv_rs_os_busy_us(us);
                    });
                }
            }
        }
        // 1b. RXCAL (`_nv038447rm`): enable RXCAL on newly-initialized links not yet in SWCFG/ACTIVE,
        //     wait 200 us, poll done.
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready && !eng.nvlink_phy_init_done) {
                continue;
            }
            for link in 0..6u8 {
                let st = nvl::link_state(eng, link);
                if st != nvl::LINK_STATE_SWCFG && st != nvl::LINK_STATE_ACTIVE {
                    nvl::start_rxcal(eng, link);
                }
            }
        }
        unsafe { nv_rs_os_busy_us(200) };
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready && !eng.nvlink_phy_init_done) {
                continue;
            }
            for link in 0..6u8 {
                let st = nvl::link_state(eng, link);
                if st != nvl::LINK_STATE_SWCFG && st != nvl::LINK_STATE_ACTIVE {
                    let _ = nvl::wait_rxcal_done(eng, link, 20, |us| unsafe {
                        nv_rs_os_busy_us(us);
                    });
                }
            }
        }
        // 1c. TX_DATA_READY (`_nv037898rm`): INITLANEENABLE (3) -> INITDLPL (4) on newly-initialized
        //     links not yet in SWCFG/ACTIVE (covers both fresh-boot INIT and reload-stale HWCFG).
        for &cmd in &[nvl::DLCMD_INITLANEENABLE, nvl::DLCMD_INITDLPL] {
            for eng in self.engines.iter_mut() {
                if !(eng.active && eng.nvlink_ready && !eng.nvlink_phy_init_done) {
                    continue;
                }
                for link in 0..6u8 {
                    let st = nvl::link_state(eng, link);
                    if st != nvl::LINK_STATE_SWCFG && st != nvl::LINK_STATE_ACTIVE {
                        let _ = nvl::send_dlcmd(eng, link, cmd, |us| unsafe {
                            nv_rs_os_busy_us(us);
                        });
                    }
                }
            }
        }
        // 1d. Init NVLTLC (`_nv038166rm`) + per-link NVLMIF (`_nv038151rm`) on newly-initialized
        //     GPUs, then request SWCFG/SAFE (0xf0014 / 0xf0024). Also nudge any non-active link
        //     on previously-initialized GPUs that dropped back to INIT (0) without touching PLL/PHY.
        //     Per `nvlink_initialize.c`, do NOT write TX_SAFE (0x64) before SWCFG.
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready) {
                continue;
            }
            if !eng.nvlink_phy_init_done {
                for link in 0..6u8 {
                    let st = nvl::link_state(eng, link);
                    nvl::init_tlc(eng, link);
                    nvl::init_mif(eng, link);
                    if st == nvl::LINK_STATE_ACTIVE {
                        nvl::request_active_to_safe(eng, link);
                    } else if st != nvl::LINK_STATE_SWCFG {
                        nvl::request_safe_state(eng, link);
                    }
                }
                eng.nvlink_phy_init_done = true;
            } else {
                for link in 0..6u8 {
                    if !eng.nvlink_links[link as usize].active
                        && nvl::link_state(eng, link) == nvl::LINK_STATE_INIT
                    {
                        nvl::request_safe_state(eng, link);
                    }
                }
            }
        }
        // Wait 100 ms for newly paired physical links to complete HWCFG -> SAFE (SWCFG == 2).
        for _ in 0..100u32 {
            unsafe { nv_rs_os_busy_us(1000) };
        }

        // 2. Write unique AN0 discovery tokens on every SAFE non-ACTIVE link.
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready) {
                continue;
            }
            let gid = eng.gpu_id;
            for link in 0..6u8 {
                if !eng.nvlink_links[link as usize].active
                    && nvl::link_state(eng, link) == nvl::LINK_STATE_SWCFG
                {
                    let tok = nvl::make_discovery_token(gid, link);
                    let _ = nvl::write_discovery_token(eng, link, tok, |us| unsafe {
                        nv_rs_os_busy_us(us);
                    });
                }
            }
        }
        for _ in 0..20u32 {
            unsafe { nv_rs_os_busy_us(1000) };
        }

        // 3. Read AN0 discovery tokens and record newly discovered remote peers.
        let mut newly_discovered = false;
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready) {
                continue;
            }
            let gid = eng.gpu_id;
            for link in 0..6u8 {
                if !eng.nvlink_links[link as usize].active
                    && nvl::link_state(eng, link) == nvl::LINK_STATE_SWCFG
                {
                    if let Some(tok) =
                        nvl::read_discovery_token(eng, link, |us| unsafe { nv_rs_os_busy_us(us) })
                    {
                        if let Some((rem_gpu, rem_link)) = nvl::parse_discovery_token(tok) {
                            if rem_gpu != gid {
                                eng.nvlink_links[link as usize].remote_gpu_id = rem_gpu;
                                eng.nvlink_links[link as usize].remote_link = rem_link;
                                newly_discovered = true;
                            }
                        }
                    }
                }
            }
        }
        if !newly_discovered {
            return;
        }

        // 3b. Run GV100 MINION link negotiation & equalization (`_nv038499rm` modes
        //     0x13/0x14/0x16 -> DLCMD 0x0d INITNEGOTIATE, 0x0e INITOPTIMIZE, 0x0f POST_INITOPTIMIZE)
        //     simultaneously across both ends of all newly discovered links before SAFE -> HS.
        for &dlcmd in &[
            nvl::DLCMD_INITNEGOTIATE,
            nvl::DLCMD_INITOPTIMIZE,
            nvl::DLCMD_POST_INITOPTIMIZE,
        ] {
            for eng in self.engines.iter_mut() {
                if !(eng.active && eng.nvlink_ready) {
                    continue;
                }
                for link in 0..6u8 {
                    let info = eng.nvlink_links[link as usize];
                    if !info.active && info.remote_gpu_id != 0 {
                        nvl::start_dlcmd(eng, link, dlcmd);
                    }
                }
            }
            for _ in 0..500u32 {
                let mut all_ready = true;
                for eng in self.engines.iter_mut() {
                    if !(eng.active && eng.nvlink_ready) {
                        continue;
                    }
                    for link in 0..6u8 {
                        let info = eng.nvlink_links[link as usize];
                        if !info.active && info.remote_gpu_id != 0 {
                            if !nvl::dlcmd_is_ready(eng, link) {
                                all_ready = false;
                            }
                        }
                    }
                }
                if all_ready {
                    break;
                }
                unsafe { nv_rs_os_busy_us(1000) };
            }
        }

        // 4a. Issue NON-BLOCKING sublink SAFE -> HS (0x04) simultaneously on all discovered links.
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready) {
                continue;
            }
            for link in 0..6u8 {
                let info = eng.nvlink_links[link as usize];
                if !info.active && info.remote_gpu_id != 0 {
                    nvl::start_sublink_hs(eng, link);
                }
            }
        }
        // Poll SUBLINK_CHANGE status (bits 1:0 == 0 -> DONE, 1 -> BUSY, 2 -> FAULT, `_nv038539rm`)
        // up to 500 ms before SAFE -> ACTIVE.
        for _ in 0..500u32 {
            let mut all_hs = true;
            for eng in self.engines.iter_mut() {
                if !(eng.active && eng.nvlink_ready) {
                    continue;
                }
                for link in 0..6u8 {
                    let info = eng.nvlink_links[link as usize];
                    if !info.active && info.remote_gpu_id != 0 {
                        if (nvl::sublink_change_status(eng, link) & 0x3) == 1 {
                            all_hs = false;
                        }
                    }
                }
            }
            if all_hs {
                break;
            }
            unsafe { nv_rs_os_busy_us(1000) };
        }
        // 4b. Issue NON-BLOCKING link SAFE -> ACTIVE (0xf0034) simultaneously on all discovered links.
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready) {
                continue;
            }
            for link in 0..6u8 {
                let info = eng.nvlink_links[link as usize];
                if !info.active && info.remote_gpu_id != 0 {
                    nvl::request_active_state(eng, link);
                }
            }
        }

        // 5. Poll up to 500 ms until discovered links reach ACTIVE (state == 3).
        for _ in 0..500u32 {
            let mut all_up = true;
            for eng in self.engines.iter_mut() {
                if !(eng.active && eng.nvlink_ready) {
                    continue;
                }
                for link in 0..6u8 {
                    let info = eng.nvlink_links[link as usize];
                    if !info.active && info.remote_gpu_id != 0 {
                        if nvl::link_state(eng, link) != nvl::LINK_STATE_ACTIVE {
                            all_up = false;
                        }
                    }
                }
            }
            if all_up {
                break;
            }
            unsafe { nv_rs_os_busy_us(1000) };
        }

        // 6. Finalize active flags and log every newly trained link.
        for eng in self.engines.iter_mut() {
            if !(eng.active && eng.nvlink_ready) {
                continue;
            }
            let gid = eng.gpu_id;
            for link in 0..6u8 {
                let info = eng.nvlink_links[link as usize];
                if !info.active && info.remote_gpu_id != 0 {
                    let st = nvl::link_state(eng, link);
                    if st == nvl::LINK_STATE_ACTIVE {
                        eng.nvlink_links[link as usize].active = true;
                    } else {
                        eng.nvlink_links[link as usize].remote_gpu_id = 0;
                        eng.nvlink_links[link as usize].remote_link = 0;
                    }
                    unsafe {
                        nv_rs_nvlink_link_log(
                            gid,
                            u32::from(link),
                            info.remote_gpu_id,
                            u32::from(info.remote_link),
                            u32::from(st),
                            u32::from(nvl::LINK_STATE_ACTIVE),
                        );
                    }
                }
            }
            // Reprogram GV100 CE PCE2LCE topology for the actual discovered peer count.
            let mut peer_ids = [0u32; 6];
            let mut peer_counts = [0u32; 6];
            let mut num_peers = 0usize;
            for link in 0..6usize {
                let info = eng.nvlink_links[link];
                if info.active && info.remote_gpu_id != 0 {
                    let mut found = false;
                    for p in 0..num_peers {
                        if peer_ids[p] == info.remote_gpu_id {
                            peer_counts[p] += 1;
                            found = true;
                            break;
                        }
                    }
                    if !found && num_peers < 6 {
                        peer_ids[num_peers] = info.remote_gpu_id;
                        peer_counts[num_peers] = 1;
                        num_peers += 1;
                    }
                }
            }
            if num_peers > 0 {
                let mut max_links = 0u32;
                for p in 0..num_peers {
                    if peer_counts[p] > max_links {
                        max_links = peer_counts[p];
                    }
                }
                let fused_off = nvl::nvlink_is_fused_off(eng);
                let topo =
                    nvl::select_gv100_pce2lce_topology(fused_off, 0, max_links, num_peers as u32);
                let mut topo_key = 0u64;
                for i in 0..9usize {
                    topo_key |= u64::from(topo.pce2lce[i] & 0xf) << (i * 4);
                }
                if eng.ce_pce2lce_key != topo_key {
                    // Quiesce & unbind the internal CE3 scrubber, then reset CE0..CE8 in
                    // NV_PMC_ENABLE (0x200) before changing PCE2LCE so newly-bonded PCEs
                    // (notably PCE8 -> LCE3) latch the updated PCE-to-LCE mapping cleanly
                    // instead of faulting with UNBOUND_INST_BLOCK.
                    let had_scrub = eng.scrub_ce.active;
                    let quiesced = !had_scrub || eng.stop_scrub_ce(runlists);
                    if quiesced {
                        const PMC_ENABLE_ALL_CE: u32 = (1 << 6)
                            | (1 << 7)
                            | (1 << 9)
                            | (1 << 10)
                            | (1 << 11)
                            | (1 << 21)
                            | (1 << 22)
                            | (1 << 23)
                            | (1 << 24);
                        let pmc = eng.rd32(0x200);
                        eng.wr32(0x200, pmc & !PMC_ENABLE_ALL_CE);
                        let _ = eng.rd32(0x200);
                        unsafe { nv_rs_os_busy_us(20) };
                        eng.wr32(0x200, pmc | PMC_ENABLE_ALL_CE);
                        let _ = eng.rd32(0x200);
                        unsafe { nv_rs_os_busy_us(20) };
                        let _ = nvl::configure_gv100_ce_pce2lce_for_topology(eng, topo);
                        eng.ce_pce2lce_key = topo_key;
                        if had_scrub {
                            eng.init_scrub_ce(runlists);
                        }
                    }
                }
            }
        }
    }

    /// Returns the 6-bit mask of ACTIVE NVLinks from `local_gpu` to `remote_gpu`.
    pub fn nvlink_mask_between(&self, local_gpu: u32, remote_gpu: u32) -> u8 {
        let Some(eng) = self.by_gpu(local_gpu) else {
            return 0;
        };
        let mut mask = 0u8;
        for (idx, link) in eng.nvlink_links.iter().enumerate() {
            if link.active && link.remote_gpu_id == remote_gpu {
                mask |= 1u8 << idx;
            }
        }
        mask
    }

    /// Iterates over all active engines with their `(gpu_id, active_mask, links)`.
    pub fn for_each_nvlink_state(
        &self,
        mut f: impl FnMut(u32, u32, [nv_rs_core::gpu::nvlink::NvlinkLiveLinkInfo; 6]),
    ) {
        for eng in self.engines.iter() {
            if !eng.active {
                continue;
            }
            let mut mask = 0u32;
            for (idx, link) in eng.nvlink_links.iter().enumerate() {
                if link.active {
                    mask |= 1u32 << idx;
                }
            }
            f(eng.gpu_id, mask, eng.nvlink_links);
        }
    }

    #[inline(never)]
    pub fn service_all_interrupts(&mut self) {
        for eng in self.engines.iter_mut() {
            if eng.active {
                eng.service_interrupts();
            }
        }
    }

    /// Programs one direction of the GV100 hardware PCIe P2P Mailbox (`_nv039581rm` ->
    /// `_nv018646rm` on `local`, `_nv018649rm` + `_nv039666rm` on `remote`).
    #[inline(never)]
    fn program_p2p_mailbox_one_way(
        local: &LiveEngine,
        bar0_l: u64,
        peer_l: u8,
        remote: &LiveEngine,
        bar0_r: u64,
        bar1_r: u64,
        peer_r: u8,
    ) {
        let local_to_remote = bar0_l.wrapping_add(0x13_9000);
        let remote_to_local = bar0_r.wrapping_add(0x13_9000);
        let remote_bar1_off = u64::from(peer_r) * 0x1_0000;
        let wmbox_addr = bar1_r.wrapping_add(remote_bar1_off);
        let off_l = u64::from(peer_l) * 0x40;
        let off_r = u64::from(peer_r) * 0x40;

        // 1. `0x20800a71` -> `_nv018646rm` (`busSetupMailboxLocal_GP100`/`GV100`) on `local`:
        let rreqmb = remote_to_local.wrapping_add(off_r).wrapping_add(0x68);
        let wreqmb = remote_to_local.wrapping_add(off_r).wrapping_add(0x70);
        local.wr32(0x13_9048 + off_l, rreqmb as u32);
        local.wr32(0x13_904c + off_l, (rreqmb >> 32) as u32);
        local.wr32(0x13_9050 + off_l, wmbox_addr as u32);
        local.wr32(0x13_9054 + off_l, (wmbox_addr >> 32) as u32);
        local.wr32(0x13_9058 + off_l, wreqmb as u32);
        local.wr32(0x13_905c + off_l, (wreqmb >> 32) as u32);
        let local_wmbox_lo = local.rd32(0x13_9040 + off_l);
        let local_wmbox_hi = local.rd32(0x13_9044 + off_l);
        let local_wmbox = (u64::from(local_wmbox_hi) << 32) | u64::from(local_wmbox_lo);

        // 2. `0x20800a72` -> `_nv018649rm` (`busSetupMailboxRemote_GP100`/`GV100`) on `remote`:
        let bar1_slot_cfg = (((remote_bar1_off >> 16) as u32) * 2) & 0x7_fffe;
        let rresp = local_to_remote
            .wrapping_add(0x1000)
            .wrapping_add(u64::from(peer_l) * 0x100);
        remote.wr32(0x13_9064 + off_r, bar1_slot_cfg);
        remote.wr32(0x13_92fc + off_r, rresp as u32);
        remote.wr32(0x13_9300 + off_r, (rresp >> 32) as u32);

        // 3. `_nv039666rm` (`kbusWriteP2PMailbox_GP100`/`GV100`) on `remote`:
        let _ = remote.rd32(0x13_9068 + off_r);
        remote.wr32(0x13_9068 + off_r, local_wmbox as u32);
        remote.wr32(0x13_906c + off_r, (local_wmbox >> 32) as u32);
    }

    /// Returns the assigned hardware peer ID (`0..7`) on `local_gpu` targeting `remote_gpu`,
    /// if a PCIe P2P Mailbox link is already active.
    pub fn peer_id_for(&self, local_gpu: u32, remote_gpu: u32) -> Option<u8> {
        let eng = self.by_gpu(local_gpu)?;
        eng.p2p_peers
            .iter()
            .position(|s| s.remote_gpu_id == remote_gpu && s.refcount > 0)
            .map(|idx| idx as u8)
    }

    /// Allocates peer IDs and programs the bidirectional GV100 hardware PCIe P2P Mailbox
    /// (`_nv039348rm` -> `_nv039581rm` in both directions) between `gpu_a` and `gpu_b`.
    #[inline(never)]
    pub fn setup_p2p_mailbox(
        &mut self,
        gpu_a: u32,
        bar0_a: u64,
        bar1_a: u64,
        gpu_b: u32,
        bar0_b: u64,
        bar1_b: u64,
    ) -> Option<(u8, u8)> {
        if gpu_a == 0 || gpu_b == 0 || gpu_a == gpu_b {
            return None;
        }
        let idx_a = self
            .engines
            .iter()
            .position(|e| e.active && e.gpu_id == gpu_a)?;
        let idx_b = self
            .engines
            .iter()
            .position(|e| e.active && e.gpu_id == gpu_b)?;
        if idx_a == idx_b {
            return None;
        }
        if let Some(peer_a) = self.engines[idx_a]
            .p2p_peers
            .iter()
            .position(|s| s.remote_gpu_id == gpu_b && s.refcount > 0)
        {
            let peer_b = self.engines[idx_a].p2p_peers[peer_a].remote_peer_id as usize;
            if peer_b < 8 && self.engines[idx_b].p2p_peers[peer_b].remote_gpu_id == gpu_a {
                self.engines[idx_a].p2p_peers[peer_a].refcount = self.engines[idx_a].p2p_peers
                    [peer_a]
                    .refcount
                    .saturating_add(1);
                self.engines[idx_b].p2p_peers[peer_b].refcount = self.engines[idx_b].p2p_peers
                    [peer_b]
                    .refcount
                    .saturating_add(1);
                return Some((peer_a as u8, peer_b as u8));
            }
        }
        let peer_a = self.engines[idx_a]
            .p2p_peers
            .iter()
            .position(|s| s.remote_gpu_id == 0)? as u8;
        let peer_b = self.engines[idx_b]
            .p2p_peers
            .iter()
            .position(|s| s.remote_gpu_id == 0)? as u8;

        let mask_a = self.nvlink_mask_between(gpu_a, gpu_b);
        let mask_b = self.nvlink_mask_between(gpu_b, gpu_a);
        let use_nvlink = mask_a != 0 && mask_b != 0;

        if use_nvlink {
            let apply_hshub =
                |eng: &mut LiveEngine, peer_id: u8, link_mask: u8| -> (u32, u32, u32) {
                    use nv_rs_core::gpu::nvlink_gv100 as nvl;
                    let mask = u32::from(link_mask & nvl::GV100_LINK_MASK);
                    let mut c0 = eng.rd32(u64::from(nvl::HSHUB_CONFIG0));
                    let mut c1 = eng.rd32(u64::from(nvl::HSHUB_CONFIG1));
                    let mut c2 = eng.rd32(u64::from(nvl::HSHUB_CONFIG2));
                    let c6 = eng.rd32(0x001f_bc18);
                    c0 &= !(1u32 << (16 + u32::from(peer_id)));
                    if peer_id < 4 {
                        let shift = u32::from(peer_id) * 8;
                        c1 = (c1 & !(0xffu32 << shift)) | (mask << shift);
                    } else {
                        let shift = u32::from(peer_id - 4) * 8;
                        c2 = (c2 & !(0xffu32 << shift)) | (mask << shift);
                    }
                    let rc = unsafe { nv_rs_runtime_request_hshub_update(eng.pci, c0, c1, c2, c6) };
                    if rc != 0 {
                        // Fallback direct write when PMU is not booted/enforcing priv level.
                        let _ = nvl::program_hshub_peer(eng, peer_id, link_mask);
                    }
                    let _ = nvl::set_use_nvlink_peer(eng, peer_id, true);
                    (
                        eng.rd32(u64::from(nvl::HSHUB_CONFIG0)),
                        eng.rd32(u64::from(nvl::HSHUB_CONFIG1)),
                        eng.rd32(u64::from(nvl::HSHUB_NUM_ACTIVE_LTCS)),
                    )
                };
            let (c0a, c1a, c2a) = apply_hshub(&mut self.engines[idx_a], peer_a, mask_a);
            let (c0b, c1b, c2b) = apply_hshub(&mut self.engines[idx_b], peer_b, mask_b);
            unsafe {
                nv_rs_nvlink_hshub_log(gpu_a, u32::from(peer_a), u32::from(mask_a), c0a, c1a, c2a);
                nv_rs_nvlink_hshub_log(gpu_b, u32::from(peer_b), u32::from(mask_b), c0b, c1b, c2b);
            }
        } else {
            Self::program_p2p_mailbox_one_way(
                &self.engines[idx_a],
                bar0_a,
                peer_a,
                &self.engines[idx_b],
                bar0_b,
                bar1_b,
                peer_b,
            );
            Self::program_p2p_mailbox_one_way(
                &self.engines[idx_b],
                bar0_b,
                peer_b,
                &self.engines[idx_a],
                bar0_a,
                bar1_a,
                peer_a,
            );
        }

        self.engines[idx_a].p2p_peers[peer_a as usize] = P2pPeerSlot {
            remote_gpu_id: gpu_b,
            remote_peer_id: peer_b,
            refcount: 1,
            is_nvlink: use_nvlink,
        };
        self.engines[idx_b].p2p_peers[peer_b as usize] = P2pPeerSlot {
            remote_gpu_id: gpu_a,
            remote_peer_id: peer_a,
            refcount: 1,
            is_nvlink: use_nvlink,
        };
        Some((peer_a, peer_b))
    }

    /// Decrements the refcount on the P2P Mailbox link between `gpu_a` and `gpu_b` and
    /// tears down both hardware slots (`_nv018452rm`) when the refcount reaches 0.
    #[inline(never)]
    pub fn teardown_p2p_mailbox(&mut self, gpu_a: u32, gpu_b: u32) {
        if gpu_a == 0 || gpu_b == 0 || gpu_a == gpu_b {
            return;
        }
        let Some(idx_a) = self
            .engines
            .iter()
            .position(|e| e.active && e.gpu_id == gpu_a)
        else {
            return;
        };
        let Some(idx_b) = self
            .engines
            .iter()
            .position(|e| e.active && e.gpu_id == gpu_b)
        else {
            return;
        };
        if let Some(peer_a) = self.engines[idx_a]
            .p2p_peers
            .iter()
            .position(|s| s.remote_gpu_id == gpu_b && s.refcount > 0)
        {
            let peer_b = self.engines[idx_a].p2p_peers[peer_a].remote_peer_id as usize;
            let new_rc = self.engines[idx_a].p2p_peers[peer_a]
                .refcount
                .saturating_sub(1);
            self.engines[idx_a].p2p_peers[peer_a].refcount = new_rc;
            if peer_b < 8 && self.engines[idx_b].p2p_peers[peer_b].remote_gpu_id == gpu_a {
                self.engines[idx_b].p2p_peers[peer_b].refcount = new_rc;
            }
            if new_rc == 0 {
                let clear_hshub = |eng: &mut LiveEngine, peer_id: u8| {
                    use nv_rs_core::gpu::nvlink_gv100 as nvl;
                    if peer_id >= 8 {
                        return;
                    }
                    let mut c0 = eng.rd32(u64::from(nvl::HSHUB_CONFIG0));
                    let mut c1 = eng.rd32(u64::from(nvl::HSHUB_CONFIG1));
                    let mut c2 = eng.rd32(u64::from(nvl::HSHUB_CONFIG2));
                    let c6 = eng.rd32(u64::from(nvl::HSHUB_CONFIG6));
                    c0 |= 1u32 << (16 + u32::from(peer_id));
                    if peer_id < 4 {
                        c1 &= !(0xffu32 << (u32::from(peer_id) * 8));
                    } else {
                        c2 &= !(0xffu32 << (u32::from(peer_id - 4) * 8));
                    }
                    let rc = unsafe { nv_rs_runtime_request_hshub_update(eng.pci, c0, c1, c2, c6) };
                    if rc != 0 {
                        nvl::clear_hshub_peer(eng, peer_id);
                    }
                };
                if self.engines[idx_a].p2p_peers[peer_a].is_nvlink {
                    clear_hshub(&mut self.engines[idx_a], peer_a as u8);
                } else {
                    self.engines[idx_a].destroy_p2p_mailbox_slot(peer_a as u8);
                }
                self.engines[idx_a].p2p_peers[peer_a] = P2pPeerSlot::empty();
                if peer_b < 8 && self.engines[idx_b].p2p_peers[peer_b].remote_gpu_id == gpu_a {
                    if self.engines[idx_b].p2p_peers[peer_b].is_nvlink {
                        clear_hshub(&mut self.engines[idx_b], peer_b as u8);
                    } else {
                        self.engines[idx_b].destroy_p2p_mailbox_slot(peer_b as u8);
                    }
                    self.engines[idx_b].p2p_peers[peer_b] = P2pPeerSlot::empty();
                }
            }
        }
    }

    #[inline(never)]
    pub fn clear_and_free(&mut self) {
        for eng in self.engines.iter_mut() {
            eng.clear_and_free();
        }
    }

    #[inline(never)]
    pub fn flush_gpu_tlb(&mut self, gpu_id: u32, pdb_phys: u64) {
        if pdb_phys == 0 {
            return;
        }
        if gpu_id != 0 {
            if let Some(eng) = self.by_gpu_mut(gpu_id) {
                let _ = eng.flush_tlb(pdb_phys);
            }
        } else {
            for eng in self.engines.iter_mut() {
                if eng.active {
                    let _ = eng.flush_tlb(pdb_phys);
                }
            }
        }
    }
}

impl Engine for LiveEnginePool {
    fn present(&self, gpu: u32) -> bool {
        self.by_gpu(gpu).is_some()
    }

    fn kernel_ids(&mut self, gpu: u32) -> KernelIds {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.kernel_ids(gpu),
            None => KernelIds {
                channel_blocks: 0,
                groups: 0,
                channels: 0,
            },
        }
    }

    fn engine_runlist(&mut self, gpu: u32, engine: u32) -> Option<u32> {
        self.by_gpu_mut(gpu)?.engine_runlist(gpu, engine)
    }

    fn ramfc_policy(&mut self, gpu: u32) -> RamfcPolicy {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.ramfc_policy(gpu),
            None => RamfcPolicy {
                flag_3f9: false,
                engine_mode_84c: Some(2),
                subdevice: 0,
            },
        }
    }

    fn timestamp(&mut self, gpu: u32) -> [u32; 2] {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.timestamp(gpu),
            None => [0, 0],
        }
    }

    fn dummy_page(&mut self, gpu: u32) -> Option<u64> {
        self.by_gpu_mut(gpu)?.dummy_page(gpu)
    }

    fn method_buffers_alloc(&mut self, gpu: u32, group: u32) -> Result<[u64; RUNQUEUES], NvStatus> {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.method_buffers_alloc(gpu, group),
            None => Err(status::INVALID_STATE),
        }
    }

    fn method_buffers_free(&mut self, gpu: u32, group: u32) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.method_buffers_free(gpu, group);
        }
    }

    fn instance_alloc(&mut self, gpu: u32, channel: u32) -> Result<Instance, NvStatus> {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.instance_alloc(gpu, channel),
            None => Err(status::INVALID_STATE),
        }
    }

    fn instance_free(&mut self, gpu: u32, channel: u32, instance: Instance) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.instance_free(gpu, channel, instance);
        }
    }

    fn instance_begin(&mut self, gpu: u32, instance: Instance, phase: Phase) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.instance_begin(gpu, instance, phase),
            None => status::INVALID_STATE,
        }
    }

    fn instance_end(&mut self, gpu: u32, instance: Instance, phase: Phase) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.instance_end(gpu, instance, phase);
        }
    }

    fn instance_zero(&mut self, gpu: u32, instance: Instance, offset: u32, bytes: u32) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.instance_zero(gpu, instance, offset, bytes),
            None => status::INVALID_STATE,
        }
    }

    fn instance_write(&mut self, gpu: u32, instance: Instance, words: &[(u32, u32)]) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.instance_write(gpu, instance, words),
            None => status::INVALID_STATE,
        }
    }

    fn instance_write64(
        &mut self,
        gpu: u32,
        instance: Instance,
        offset: u32,
        value: u64,
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.instance_write64(gpu, instance, offset, value),
            None => status::INVALID_STATE,
        }
    }

    fn instance_flush(&mut self, gpu: u32, instance: Instance) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.instance_flush(gpu, instance);
        }
    }

    fn instance_modify(
        &mut self,
        gpu: u32,
        instance: Instance,
        offset: u32,
        clear: u32,
        set: u32,
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.instance_modify(gpu, instance, offset, clear, set),
            None => status::INVALID_STATE,
        }
    }

    fn userd_block_available(&self, gpu: u32, block: u32, owner: u64) -> bool {
        self.by_gpu(gpu).is_none_or(|engine| {
            !engine.has_pascal_userd_bar1()
                || unsafe { nv_rs_rmapi_userd_block_available(gpu, block, owner) }
        })
    }

    fn pascal_userd_slot(&self, gpu: u32, channel: u32) -> Result<Option<(u64, u64)>, NvStatus> {
        self.by_gpu(gpu)
            .ok_or(status::NOT_SUPPORTED)?
            .pascal_userd_slot(gpu, channel)
    }

    fn clear_pascal_userd_block(&mut self, gpu: u32, userd: u64) -> NvStatus {
        self.by_gpu_mut(gpu)
            .map_or(status::INVALID_STATE, |engine| {
                engine.clear_pascal_userd_block(gpu, userd)
            })
    }

    fn mmu_v1(&mut self, gpu: u32) -> bool {
        self.by_gpu(gpu).is_some_and(|e| e.uses_mmu_v1())
    }

    fn userd_prealloc(&mut self, gpu: u32, channels: u32) -> Result<u64, NvStatus> {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.userd_prealloc(gpu, channels),
            None => Err(status::INVALID_STATE),
        }
    }

    fn userd_clear(&mut self, gpu: u32, address: u64, bytes: u32) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.userd_clear(gpu, address, bytes),
            None => status::INVALID_STATE,
        }
    }

    fn bind(&mut self, gpu: u32, channel: u32, word: u32) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.bind(gpu, channel, word),
            None => status::INVALID_STATE,
        }
    }

    fn enable(&mut self, gpu: u32, channel: u32) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.enable(gpu, channel),
            None => status::INVALID_STATE,
        }
    }

    fn disable(&mut self, gpu: u32, channel: u32) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.disable(gpu, channel),
            None => status::INVALID_STATE,
        }
    }

    fn channel_idle(&mut self, gpu: u32, channel: u32) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.channel_idle(gpu, channel);
        }
    }

    fn unbind(&mut self, gpu: u32, channel: u32) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.unbind(gpu, channel),
            None => status::INVALID_STATE,
        }
    }

    fn channel_status(&mut self, gpu: u32, channel: u32) -> u32 {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.channel_status(gpu, channel),
            None => 0,
        }
    }

    fn bus_flush(&mut self, gpu: u32) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.bus_flush(gpu);
        }
    }

    fn runlist_flush(&mut self, gpu: u32) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.runlist_flush(gpu);
        }
    }

    fn runlist_begin(&mut self, gpu: u32, runlist: u32) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.runlist_begin(gpu, runlist),
            None => status::INVALID_STATE,
        }
    }

    fn runlist_wait(&mut self, gpu: u32, runlist: u32) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.runlist_wait(gpu, runlist),
            None => status::INVALID_STATE,
        }
    }

    fn runlist_prefix_entries(&self, gpu: u32, runlist: u32) -> usize {
        self.by_gpu(gpu)
            .map_or(0, |e| e.runlist_prefix_entries(gpu, runlist))
    }

    fn runlist_max_entries(&self, gpu: u32) -> usize {
        self.by_gpu(gpu)
            .map_or(0x2_0000 / 16, |e| e.runlist_max_entries(gpu))
    }

    fn runlist_group(&mut self, gpu: u32, header: [u32; 4]) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.runlist_group(gpu, header),
            None => status::INVALID_STATE,
        }
    }

    fn runlist_channel(&mut self, gpu: u32, entry: [u32; 4]) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.runlist_channel(gpu, entry),
            None => status::INVALID_STATE,
        }
    }

    fn runlist_submit(&mut self, gpu: u32, runlist: u32) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.runlist_submit(gpu, runlist),
            None => status::INVALID_STATE,
        }
    }

    fn timeslice_fields(&mut self, gpu: u32, microseconds: u64) -> Result<(u8, u8), NvStatus> {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.timeslice_fields(gpu, microseconds),
            None => Err(status::INVALID_STATE),
        }
    }

    fn set_timeslice(
        &mut self,
        gpu: u32,
        runlist: Option<u32>,
        group: u32,
        microseconds: u64,
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.set_timeslice(gpu, runlist, group, microseconds),
            None => status::INVALID_STATE,
        }
    }

    fn preempt_group(
        &mut self,
        gpu: u32,
        group: u32,
        wait: bool,
        timeout_us: Option<u32>,
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.preempt_group(gpu, group, wait, timeout_us),
            None => status::INVALID_STATE,
        }
    }

    fn video_notify_begin(&mut self, gpu: u32, address: u64, size: u64) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.video_notify_begin(gpu, address, size),
            None => status::INVALID_STATE,
        }
    }

    fn video_notify_write(
        &mut self,
        gpu: u32,
        address: u64,
        offset: u64,
        bytes: &[u8],
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.video_notify_write(gpu, address, offset, bytes),
            None => status::INVALID_STATE,
        }
    }

    fn video_notify_end(&mut self, gpu: u32, address: u64) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.video_notify_end(gpu, address);
        }
    }

    fn video_object_alloc(
        &mut self,
        gpu: u32,
        channel: u32,
        runlist: u32,
        instance: Instance,
        class: u32,
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.video_object_alloc(gpu, channel, runlist, instance, class),
            None => status::OK,
        }
    }
    fn gr_object_alloc(&mut self, gpu: u32, object: &GrObject) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.gr_object_alloc(gpu, object),
            None => status::INVALID_STATE,
        }
    }

    fn gr_object_free(&mut self, gpu: u32, object: &GrObject) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.gr_object_free(gpu, object);
        }
    }

    fn gr_context_buffers(
        &mut self,
        gpu: u32,
        group: u32,
        buffers: &mut [ContextBuffer; CONTEXT_BUFFERS],
    ) -> Result<usize, NvStatus> {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.gr_context_buffers(gpu, group, buffers),
            None => Err(status::INVALID_STATE),
        }
    }

    fn promote_ctx(
        &mut self,
        gpu: u32,
        group: u32,
        channel: u32,
        instance: Instance,
        entries: &[PromoteEntry],
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.promote_ctx(gpu, group, channel, instance, entries),
            None => status::INVALID_STATE,
        }
    }

    fn evict_ctx(&mut self, gpu: u32, group: u32, channel: u32, instance: Instance) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.evict_ctx(gpu, group, channel, instance),
            None => status::INVALID_STATE,
        }
    }

    fn scrub_video_memory(
        &mut self,
        gpu: u32,
        offset: u64,
        bytes: u64,
        runlists: &dyn RunlistOwner,
    ) -> NvStatus {
        #[cfg(not(nv_rs_edu_guest))]
        match crate::gsp_route::zero_video(gpu, offset, bytes) {
            Some(true) => return status::OK,
            Some(false) => return NvStatus(0x65), // NV_ERR_TIMEOUT
            None => {}
        }
        match self.by_gpu_mut(gpu) {
            Some(e) => e.scrub_video_memory(gpu, offset, bytes, runlists),
            None => status::OK,
        }
    }

    fn p2p_mailbox_setup(
        &mut self,
        gpu_a: u32,
        bar0_a: u64,
        bar1_a: u64,
        gpu_b: u32,
        bar0_b: u64,
        bar1_b: u64,
    ) -> Option<(u8, u8)> {
        self.setup_p2p_mailbox(gpu_a, bar0_a, bar1_a, gpu_b, bar0_b, bar1_b)
    }

    fn p2p_mailbox_teardown(&mut self, gpu_a: u32, gpu_b: u32) {
        self.teardown_p2p_mailbox(gpu_a, gpu_b);
    }

    fn default_page_dir(&mut self, gpu: u32) -> Option<u64> {
        self.by_gpu_mut(gpu).and_then(|e| e.default_page_dir(gpu))
    }

    fn map_default_sysmem(
        &mut self,
        gpu: u32,
        va: u64,
        os_token: u64,
        start_page: u64,
        page_count: u64,
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.map_default_sysmem(gpu, va, os_token, start_page, page_count),
            None => status::OK,
        }
    }

    fn map_default_vram(
        &mut self,
        gpu: u32,
        va: u64,
        vram_phys: u64,
        size: u64,
        pte_kind: u8,
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.map_default_vram(gpu, va, vram_phys, size, pte_kind),
            None => status::OK,
        }
    }

    fn unmap_default_vram(&mut self, gpu: u32, va: u64, size: u64) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.unmap_default_vram(gpu, va, size);
        }
    }

    fn unmap_default_vram_checked(
        &mut self,
        gpu: u32,
        va: u64,
        size: u64,
        restore_sparse: bool,
    ) -> NvStatus {
        if size == 0 {
            return status::OK;
        }
        if let Some(e) = self.by_gpu_mut(gpu) {
            return e.unmap_default_vram_checked(gpu, va, size, restore_sparse);
        }
        #[cfg(not(nv_rs_edu_guest))]
        {
            if crate::gsp_route::take_pre_unmapped_dma(gpu, 0, 0, va, size) {
                return status::OK;
            }
            if let Some(st) =
                crate::gsp_route::ga10x_unmap_default_root(gpu, va, size, restore_sparse)
            {
                return st;
            }
        }
        // Fail closed when no live engine slot retired these PTEs.
        status::NOT_SUPPORTED
    }

    fn defers_dma_map_commit(&self, gpu: u32) -> bool {
        if self.by_gpu(gpu).is_some() {
            return false;
        }
        #[cfg(not(nv_rs_edu_guest))]
        {
            crate::gsp_route::ga10x_gpu(gpu)
        }
        #[cfg(nv_rs_edu_guest)]
        {
            false
        }
    }

    fn unmap_space(&mut self, gpu: u32, pdb_phys: u64, va: u64, size: u64) -> NvStatus {
        self.unmap_space_checked(gpu, pdb_phys, 0, va, size, false)
    }

    fn unmap_space_checked(
        &mut self,
        gpu: u32,
        pdb_phys: u64,
        space_id: u64,
        va: u64,
        size: u64,
        restore_sparse: bool,
    ) -> NvStatus {
        if size == 0 {
            return status::OK;
        }
        if let Some(e) = self.by_gpu_mut(gpu) {
            return e.unmap_space(gpu, pdb_phys, va, size);
        }
        #[cfg(not(nv_rs_edu_guest))]
        {
            if crate::gsp_route::take_pre_unmapped_dma(gpu, pdb_phys, space_id, va, size) {
                return status::OK;
            }
            if let Some(st) = crate::gsp_route::ga10x_unmap_root(
                gpu,
                pdb_phys,
                space_id,
                va,
                size,
                restore_sparse,
            ) {
                return st;
            }
        }
        status::NOT_SUPPORTED
    }

    #[allow(clippy::too_many_arguments)]
    fn map_space_sysmem_with_flags(
        &mut self,
        gpu: u32,
        pdb_phys: u64,
        va: u64,
        os_token: u64,
        start_page: u64,
        page_count: u64,
        pte_kind: u8,
        read_only: bool,
        volatile: bool,
        restore_sparse: bool,
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.map_space_sysmem_with_flags(
                gpu,
                pdb_phys,
                va,
                os_token,
                start_page,
                page_count,
                pte_kind,
                read_only,
                volatile,
                restore_sparse,
            ),
            None => {
                #[cfg(not(nv_rs_edu_guest))]
                let gsp_pdb_ok =
                    pdb_phys == 0 || crate::gsp_route::ga10x_has_vas_root(gpu, pdb_phys);
                #[cfg(nv_rs_edu_guest)]
                let gsp_pdb_ok = pdb_phys == 0;
                if !gsp_pdb_ok || !matches!(pte_kind, 0 | 0x06) {
                    return status::NOT_SUPPORTED;
                }
                status::OK
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn map_space_vram_with_flags(
        &mut self,
        gpu: u32,
        pdb_phys: u64,
        va: u64,
        vram_phys: u64,
        size: u64,
        pte_kind: u8,
        read_only: bool,
        volatile: bool,
        restore_sparse: bool,
    ) -> NvStatus {
        match self.by_gpu_mut(gpu) {
            Some(e) => e.map_space_vram_with_flags(
                gpu,
                pdb_phys,
                va,
                vram_phys,
                size,
                pte_kind,
                read_only,
                volatile,
                restore_sparse,
            ),
            None => {
                #[cfg(not(nv_rs_edu_guest))]
                let gsp_pdb_ok =
                    pdb_phys == 0 || crate::gsp_route::ga10x_has_vas_root(gpu, pdb_phys);
                #[cfg(nv_rs_edu_guest)]
                let gsp_pdb_ok = pdb_phys == 0;
                if !gsp_pdb_ok {
                    return status::NOT_SUPPORTED;
                }
                status::OK
            }
        }
    }

    fn clear_last_map_unconfirmed(&mut self, gpu: u32) {
        if let Some(e) = self.by_gpu_mut(gpu) {
            e.clear_last_map_unconfirmed(gpu);
        }
    }

    fn take_last_map_unconfirmed(&mut self, gpu: u32) -> bool {
        self.by_gpu_mut(gpu)
            .is_some_and(|e| e.take_last_map_unconfirmed(gpu))
    }

    fn take_last_map_touched_ptes(&mut self, gpu: u32) -> bool {
        self.by_gpu_mut(gpu)
            .is_some_and(|e| e.take_last_map_touched_ptes(gpu))
    }

    fn last_map_unconfirmed(&self) -> bool {
        self.engines
            .iter()
            .any(|e| e.active && e.last_map_unconfirmed())
    }

    fn address_space_active(&self, gpu: u32) -> bool {
        if self.by_gpu(gpu).is_some() {
            return true;
        }
        #[cfg(not(nv_rs_edu_guest))]
        if crate::gsp_route::ga10x_gpu(gpu) {
            return true;
        }
        false
    }

    fn space_active(&self, gpu: u32, pdb_phys: u64, space_id: u64) -> bool {
        if self.by_gpu(gpu).is_some() {
            return true;
        }
        #[cfg(not(nv_rs_edu_guest))]
        {
            return crate::gsp_route::ga10x_space_active(gpu, pdb_phys, space_id);
        }
        #[cfg(nv_rs_edu_guest)]
        {
            let _ = (pdb_phys, space_id);
            false
        }
    }

    fn space_retired(&self, gpu: u32, pdb_phys: u64, space_id: u64) -> bool {
        #[cfg(not(nv_rs_edu_guest))]
        {
            crate::gsp_route::ga10x_space_retired(gpu, pdb_phys, space_id)
        }
        #[cfg(nv_rs_edu_guest)]
        {
            let _ = (gpu, pdb_phys, space_id);
            false
        }
    }
}

/// Encodes a GV100 MMU v2 4 KiB coherent sysmem PTE (`NV_MMU_VER2_PTE_*`) with `read_only`
/// (bit 6) and `volatile` (bit 3) attributes.
pub(crate) const fn default_space_sysmem_pte(phys: u64, read_only: bool, volatile: bool) -> u64 {
    nv_rs_core::mmu::v2_map::encode_v2_pte(phys, 2, 0, read_only, volatile)
}

/// Encodes a GV100 MMU v2 4 KiB VRAM PTE (`NV_MMU_VER2_PTE_*`) with `pte_kind` (bits 63:56),
/// `read_only` (bit 6), and `volatile` (bit 3) attributes.
pub(crate) const fn default_space_vram_pte(
    phys: u64,
    pte_kind: u8,
    read_only: bool,
    volatile: bool,
) -> u64 {
    nv_rs_core::mmu::v2_map::encode_v2_pte(phys, 0, pte_kind, read_only, volatile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    #[test]
    fn preempt_wait_honors_manual_timeout_budget_and_default() {
        let mut sleeps = 0u32;
        let st_5ms = preempt_wait_loop(Some(5_000), || 1 << 20, || sleeps += 1);
        assert_eq!(st_5ms, NvStatus(0x65));
        assert_eq!(sleeps, 5_000);

        let mut zero_sleeps = 0u32;
        let st_0 = preempt_wait_loop(Some(0), || 1 << 20, || zero_sleeps += 1);
        assert_eq!(st_0, NvStatus(0x65));
        assert_eq!(zero_sleeps, 0);

        let ok_sleeps = Cell::new(0u32);
        let st_ok = preempt_wait_loop(
            Some(5_000),
            || if ok_sleeps.get() >= 3 { 0 } else { 1 << 20 },
            || ok_sleeps.set(ok_sleeps.get() + 1),
        );
        assert_eq!(st_ok, status::OK);
        assert_eq!(ok_sleeps.get(), 3);

        let mut def_sleeps = 0u32;
        let st_def = preempt_wait_loop(None, || 1 << 20, || def_sleeps += 1);
        assert_eq!(st_def, NvStatus(0x65));
        assert_eq!(def_sleeps, 50_000);
    }

    #[test]
    fn runlist_wait_loop_clears_or_times_out() {
        let sleeps = Cell::new(0u32);
        assert!(runlist_wait_loop(
            || if sleeps.get() >= 2 { 0 } else { 1 << 20 },
            || sleeps.set(sleeps.get() + 1),
        ));
        assert_eq!(sleeps.get(), 2);

        let mut timeout_sleeps = 0u32;
        assert!(!runlist_wait_loop(|| 1 << 20, || timeout_sleeps += 1));
        assert_eq!(timeout_sleeps, 50_000);
    }

    #[test]
    fn live_engine_unmap_default_vram_checked_and_sysmem_flags_contracts() {
        let mut eng = LiveEngine::new();
        // Inactive LiveEngine fails closed on nonzero unmap and accepts zero-size unmap.
        assert_eq!(
            eng.unmap_default_vram_checked(1, 0x1_0000, 0, false),
            status::OK
        );
        assert_eq!(
            eng.unmap_default_vram_checked(1, 0x1_0000, 0x1000, false),
            status::INVALID_STATE
        );
        // LiveEngine accepts valid read_only / volatile combinations on default space (reaching
        // `ensure_rm_default_pdb` -> NO_MEMORY when inactive), while still rejecting nonzero
        // sysmem pte_kind or nonzero explicit PDBs with NOT_SUPPORTED.
        assert_eq!(
            eng.map_space_sysmem_with_flags(1, 0, 0x1_0000, 1, 0, 1, 0x06, false, true, false),
            status::NOT_SUPPORTED
        );
        assert_eq!(
            eng.map_space_sysmem_with_flags(1, 0, 0x1_0000, 1, 0, 1, 0x00, true, true, false),
            status::NO_MEMORY
        );
        assert_eq!(
            eng.map_space_sysmem_with_flags(1, 0, 0x1_0000, 1, 0, 1, 0x00, false, false, true),
            status::NO_MEMORY
        );
        assert_eq!(
            eng.map_space_sysmem_with_flags(1, 0x2000, 0x1_0000, 1, 0, 1, 0x00, false, true, false),
            status::NOT_SUPPORTED
        );
        assert_eq!(
            eng.map_space_vram_with_flags(1, 0, 0x1_0000, 0x2_0000, 0x1000, 0xfe, true, true, true),
            status::NO_MEMORY
        );
        assert_eq!(
            eng.map_space_vram_with_flags(
                1, 0x2000, 0x1_0000, 0x2_0000, 0x1000, 0xfe, false, false, false
            ),
            status::NOT_SUPPORTED
        );

        // `last_map_unconfirmed` and `last_map_touched_ptes` lifecycle on LiveEngine.
        assert!(!eng.last_map_unconfirmed());
        assert!(!eng.take_last_map_touched_ptes(1));
        eng.last_map_unconfirmed = true;
        eng.last_map_touched_ptes = true;
        assert!(eng.last_map_unconfirmed());
        assert!(eng.take_last_map_unconfirmed(1));
        assert!(!eng.last_map_unconfirmed());
        assert!(eng.take_last_map_touched_ptes(1));
        assert!(!eng.take_last_map_touched_ptes(1));
        eng.last_map_unconfirmed = true;
        eng.last_map_touched_ptes = true;
        eng.clear_last_map_unconfirmed(1);
        assert!(!eng.last_map_unconfirmed());
        assert!(!eng.take_last_map_touched_ptes(1));

        // Verify MMU v2 PTE encoding bits for default-space sysmem & VRAM (`read_only` bit 6,
        // `volatile` bit 3, `APERTURE` bits 2:1, `VALID` bit 0, `KIND` bits 63:56).
        let phys = 0x0012_3450_0000u64;
        let addr_bits = (phys >> 12) << 8;
        assert_eq!(
            default_space_sysmem_pte(phys, false, false),
            addr_bits | 0x05
        );
        assert_eq!(
            default_space_sysmem_pte(phys, false, true),
            addr_bits | 0x0d
        );
        assert_eq!(
            default_space_sysmem_pte(phys, true, false),
            addr_bits | 0x45
        );
        assert_eq!(default_space_sysmem_pte(phys, true, true), addr_bits | 0x4d);
        let kind_bits = 0xfeu64 << 56;
        assert_eq!(
            default_space_vram_pte(phys, 0xfe, false, false),
            kind_bits | addr_bits | 0x01
        );
        assert_eq!(
            default_space_vram_pte(phys, 0xfe, false, true),
            kind_bits | addr_bits | 0x09
        );
        assert_eq!(
            default_space_vram_pte(phys, 0xfe, true, false),
            kind_bits | addr_bits | 0x41
        );
        assert_eq!(
            default_space_vram_pte(phys, 0xfe, true, true),
            kind_bits | addr_bits | 0x49
        );

        // LiveEnginePool allows GA10x default-root generic sysmem (0x06) and VRAM flags when
        // GSP-routed (no LiveEngine entry), while rejecting unrepresentable kinds and unknown
        // nonzero PDBs, returning OK on default-root unmap when no GPU or GSP session exists,
        // and failing closed with NOT_SUPPORTED when retirement on an explicit PDB cannot be
        // confirmed.
        let mut pool = LiveEnginePool::new();
        assert_eq!(
            pool.map_space_sysmem_with_flags(
                0x1060,
                0,
                0x1_2000_0000,
                1,
                0,
                1,
                0x06,
                false,
                true,
                false
            ),
            status::OK
        );
        assert_eq!(
            pool.map_space_sysmem_with_flags(
                0x1060,
                0,
                0x1_2000_0000,
                1,
                0,
                1,
                0x06,
                true,
                false,
                true
            ),
            status::OK
        );
        assert_eq!(
            pool.map_space_sysmem_with_flags(
                0x1060,
                0,
                0x1_2000_0000,
                1,
                0,
                1,
                0x08,
                false,
                true,
                false
            ),
            status::NOT_SUPPORTED
        );
        assert_eq!(
            pool.map_space_sysmem_with_flags(
                0x1060,
                0x2000_0000,
                0x1_2000_0000,
                1,
                0,
                1,
                0x06,
                false,
                true,
                false
            ),
            status::NOT_SUPPORTED
        );
        assert_eq!(
            pool.map_space_vram_with_flags(
                0x1060,
                0,
                0x1_2000_0000,
                0x4000_0000,
                0x1000,
                0x06,
                true,
                true,
                true
            ),
            status::OK
        );
        assert_eq!(
            pool.map_space_vram_with_flags(
                0x1060,
                0x2000_0000,
                0x1_2000_0000,
                0x4000_0000,
                0x1000,
                0x06,
                false,
                false,
                false
            ),
            status::NOT_SUPPORTED
        );
        assert_eq!(
            pool.unmap_default_vram_checked(0x1060, 0x1_2000_0000, 0, false),
            status::OK
        );
        #[cfg(not(nv_rs_edu_guest))]
        assert_eq!(
            pool.unmap_default_vram_checked(0x1060, 0x1_2000_0000, 0x1000, false),
            status::OK
        );
        #[cfg(nv_rs_edu_guest)]
        assert_eq!(
            pool.unmap_default_vram_checked(0x1060, 0x1_2000_0000, 0x1000, false),
            status::NOT_SUPPORTED
        );
        // An explicit non-zero PDB with no live engine or active GSP VAS cannot confirm
        // retirement and must fail closed with NOT_SUPPORTED.
        assert_eq!(
            pool.unmap_space_checked(0x1060, 0x2000_0000, 1, 0x1_2000_0000, 0x1000, false),
            status::NOT_SUPPORTED
        );
    }
}
