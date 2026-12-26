//! GTX 1080 Ti / GP102 engine interrupts for the Pascal runtime: the engines' non-stall interrupts
//! as RM events, and prompt service of the PGRAPH stall interrupt and of PFIFO's for software
//! methods. Pure decision logic over
//! [`Bar0`]; the kernel side (`kernel/gp102_events.rs`) owns the MSI vector, RM event posting,
//! locks, and bring-up notes.
//!
//! Adapted from dcr000's GP100 fix (`c32b2ccf`). Registers (Nouveau v6.8, shared across GP10x):
//! - `NV_PMC_INTR(0)` `0x100` stall, `NV_PMC_INTR(1)` `0x104` non-stall; enables read back at
//!   `0x140`/`0x144`, set at `0x160`/`0x164`, cleared at `0x180`/`0x184`
//!   (`nvkm/subdev/mc/gp100.c` `gp100_mc_intr_update`, `gf100_mc_intr_stat`).
//! - One PMC bit per engine from `NV_PTOP_DEVICE_INFO` `0x22700`
//!   (`nvkm/subdev/top/gk104.c` `gk104_top_oneinit`: GR type 0, LCE type `0x13`).
//! - GR non-stall status `0x400120` bit 1, write 1 to clear; enabled by `0x400124 = 2` in
//!   `gp107_gr.rs` (`nvkm/engine/gr/gf100.c` `gf100_gr_init`).
//! - LCE `i` status `0x104410 + 0x80 * i`, bit 1 `NONBLOCKPIPE`, write 1 to clear; enable
//!   `0x10440c + 0x80 * i` (`nvkm/engine/ce/gp100.c` `gp100_ce_intr`).
//! - PFIFO has bit 8 in both trees. In the non-stall one it reports a channel's own interrupt method, with which OpenGL
//!   and Vulkan end their frames: `0x2100` bit 31, enabled there by `0x2528`. Stock acknowledges the bit and notifies the
//!   HOST engine, `NV2080_NOTIFIERS_FIFO_EVENT_MTHD` (580.178.04 `_nv027982rm`, `_nv028247rm` [A]; `0x2528` =
//!   `0x80000000` on a GTX 1070 [O]).
//! - MSI re-arm `NV_XVE` `0x88704 = 0` (`nvkm/subdev/pci/gp100.c` `gp100_pci_msi_rearm`).

use crate::fifo::init::{pbdma_count, PBDMA_COUNT_REG};
use crate::fifo::load::INTERRUPT_ENABLE;
use crate::gpu::gv100_irq_service::{
    PFIFO_INTR_0, PFIFO_INTR_0_CHANNEL_INTR, PFIFO_INTR_0_PBDMA_INTR, PMC_BIT_PFIFO,
    PPBDMA_INTR_0_DEVICE, PPBDMA_INTR_EN_0_BASE, PPBDMA_STRIDE,
};

pub const PMC_INTR_STALL: u32 = 0x100;
pub const PMC_INTR_NONSTALL: u32 = 0x104;
pub const PMC_INTR_EN_STALL: u32 = 0x140;
pub const PMC_INTR_EN_NONSTALL: u32 = 0x144;
pub const PMC_INTR_EN_SET_STALL: u32 = 0x160;
pub const PMC_INTR_EN_SET_NONSTALL: u32 = 0x164;
pub const PMC_INTR_EN_CLEAR_STALL: u32 = 0x180;
pub const PMC_INTR_EN_CLEAR_NONSTALL: u32 = 0x184;
pub const MSI_REARM: u32 = 0x8_8704;
pub const PTOP_DEVICE_INFO: u32 = 0x2_2700;
pub const GR_NONSTALL_STATUS: u32 = 0x40_0120;
pub const GR_NONSTALL_ENABLE: u32 = 0x40_0124;
pub const CE_INTR_ENABLE: u32 = 0x10_440c;
pub const CE_INTR_STATUS: u32 = 0x10_4410;
pub const CE_STRIDE: u32 = 0x80;
pub const NONSTALL_BIT: u32 = 2;
/// Which bits of `0x2100` PFIFO reports in the non-stall tree.
pub const PFIFO_INTR_EN_NONSTALL: u32 = 0x2528;
pub const MAX_LCE: usize = 9;
/// GP102 exposes CE0..CE3 (2 shared GRCEs + 2 async CEs, matching `kernel_ce::default_for_arch`).
pub const GP102_CE_PRESENT: u32 = 0x0f;

pub const SLOT_GR0: u32 = 0;
pub const fn slot_of_lce(lce: usize) -> u32 {
    1 + lce as u32
}
/// The HOST engine (`SLOT_FIFO` of `kernel/ga10x_events.rs`).
pub const SLOT_FIFO: u32 = 28;

pub const STORM_WINDOW_NS: u64 = 100_000_000;
pub const STORM_LIMIT: u32 = 20_000;
pub const STALL_LIMIT: u32 = 500;
/// Bounded back-to-back GR stall re-service passes before parking a stubborn bit.
pub const MAX_STALL_RETRIES: u32 = 4;

/// A GR stall bit that is still pending after a service pass stays masked. The deferred worker
/// then services it again, at most [`MAX_STALL_RETRIES`] times in a row: `Some(count)` is the
/// new count for one more queued pass, `None` leaves the bit parked until the next interrupt.
/// The count restarts when the bit is re-enabled.
pub const fn stall_requeue(requeues: u32) -> Option<u32> {
    if requeues < MAX_STALL_RETRIES {
        Some(requeues + 1)
    } else {
        None
    }
}

pub mod mode {
    pub const NONSTALL: u32 = 1;
    pub const GR_STALL: u32 = 2;
    /// PFIFO's stall interrupt for the software methods ([`crate::fifo::sw_method`]).
    pub const SW_METHODS: u32 = 4;
}

/// Bring-up notes `0x4c47_03d0..0x4c47_03df` (separate from GP100's `0x4c47_03e0..0x4c47_03f0`).
pub mod note {
    pub const START: u32 = 0x4c47_03d0;
    pub const NONSTALL_MASK: u32 = 0x4c47_03d1;
    pub const STALL_MASK: u32 = 0x4c47_03d2;
    pub const EN_STALL_BEFORE: u32 = 0x4c47_03d3;
    pub const EN_NONSTALL_BEFORE: u32 = 0x4c47_03d4;
    pub const SOURCE_ENABLES: u32 = 0x4c47_03d5;
    pub const IRQS: u32 = 0x4c47_03d7;
    pub const POSTS: u32 = 0x4c47_03d8;
    pub const SEEN: u32 = 0x4c47_03d9;
    pub const STALL_SERVICED: u32 = 0x4c47_03da;
    pub const FLAGS: u32 = 0x4c47_03db;
    pub const STUCK: u32 = 0x4c47_03dc;
    pub const FOREIGN: u32 = 0x4c47_03dd;
    pub const EN_NONSTALL_AFTER: u32 = 0x4c47_03de;
    pub const EN_STALL_AFTER: u32 = 0x4c47_03df;
}

pub mod flags {
    pub const TRIPPED: u32 = 1;
    pub const STALL_PARKED: u32 = 2;
    pub const POST_DEFERRED: u32 = 4;
    pub const STALL_LOCK_BUSY: u32 = 8;
    pub const STALL_STORM: u32 = 16;
}

pub trait Bar0 {
    fn rd(&mut self, offset: u32) -> u32;
    fn wr(&mut self, offset: u32, value: u32);
    fn failed(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routing {
    pub gr_bit: u32,
    pub ce_bit: [u32; MAX_LCE],
}

/// A source of the non-stall tree. `bit` of the register `status` is set while it is pending; writing it acknowledges.
#[derive(Clone, Copy)]
struct Source {
    /// Mask of its bit in the PMC tree.
    pmc: u32,
    status: u32,
    bit: u32,
    slot: u32,
}

impl Routing {
    pub const NONE: Self = Self {
        gr_bit: u32::MAX,
        ce_bit: [u32::MAX; MAX_LCE],
    };

    /// The sources with a PMC bit, in the order of their service.
    fn sources(&self) -> impl Iterator<Item = Source> + '_ {
        let engine = |bit: u32, status, slot| Source {
            pmc: 1u32.checked_shl(bit).unwrap_or(0),
            status,
            bit: NONSTALL_BIT,
            slot,
        };
        let copy_engines = self.ce_bit.iter().enumerate().map(move |(lce, &bit)| {
            engine(
                bit,
                CE_INTR_STATUS + CE_STRIDE * lce as u32,
                slot_of_lce(lce),
            )
        });
        let fifo = Source {
            pmc: PMC_BIT_PFIFO,
            status: PFIFO_INTR_0,
            bit: PFIFO_INTR_0_CHANNEL_INTR,
            slot: SLOT_FIFO,
        };
        [engine(self.gr_bit, GR_NONSTALL_STATUS, SLOT_GR0)]
            .into_iter()
            .chain(copy_engines)
            .chain([fifo])
            .filter(|source| source.pmc != 0)
    }

    pub fn from_ptop(mut read: impl FnMut(u32) -> u32, ce_present: u32) -> Self {
        let mut r = Self::NONE;
        let (mut kind, mut inst, mut intr) = (u32::MAX, 0u32, u32::MAX);
        for i in 0..64 {
            let d = read(i);
            if d == u32::MAX {
                break;
            }
            match d & 3 {
                0 => continue,
                1 => inst = (d >> 26) & 0xf,
                2 => {
                    if d & 8 != 0 {
                        intr = (d >> 15) & 0x1f;
                    }
                }
                _ => kind = (d >> 2) & 0x1fff_ffff,
            }
            if d & 0x8000_0000 != 0 {
                continue;
            }
            if kind == 0 && intr < 32 {
                r.gr_bit = intr;
            } else if kind == 0x13
                && (inst as usize) < MAX_LCE
                && intr < 32
                && ce_present & (1 << inst) != 0
            {
                r.ce_bit[inst as usize] = intr;
            }
            kind = u32::MAX;
            inst = 0;
            intr = u32::MAX;
        }
        r
    }

    /// Every source, or none where PTOP names no engine: such a device can't be read.
    pub fn nonstall_mask(&self) -> u32 {
        match self.sources().fold(0, |mask, source| mask | source.pmc) {
            PMC_BIT_PFIFO => 0,
            mask => mask,
        }
    }

    pub fn gr_stall_mask(&self) -> u32 {
        if self.gr_bit < 32 {
            1 << self.gr_bit
        } else {
            0
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Top {
    pub claimed: bool,
    pub slots: u32,
    pub stuck: u32,
    pub stall: bool,
    pub foreign: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqResult {
    None,
    Handled,
    WakeThread,
}

fn top_inner(
    io: &mut impl Bar0,
    routing: &Routing,
    nonstall_mask: u32,
    stall_mask: u32,
) -> (Top, bool) {
    let mut t = Top::default();
    if io.failed() {
        return (t, true);
    }
    let stall = io.rd(PMC_INTR_STALL);
    let en0 = io.rd(PMC_INTR_EN_STALL);
    let raw = io.rd(PMC_INTR_NONSTALL);
    if io.failed()
        || super::gr_golden::is_pri_error(stall)
        || super::gr_golden::is_pri_error(en0)
        || super::gr_golden::is_pri_error(raw)
    {
        return (t, true);
    }
    let p = raw & nonstall_mask;
    // The slots whose status shows them pending.
    let mut shown = 0;
    for source in routing.sources().filter(|source| p & source.pmc != 0) {
        let status = io.rd(source.status);
        if io.failed() || super::gr_golden::is_pri_error(status) {
            return (t, true);
        }
        if status & source.bit != 0 {
            shown |= 1 << source.slot;
        }
    }
    if stall_mask != 0 && stall & stall_mask != 0 {
        io.wr(PMC_INTR_EN_CLEAR_STALL, stall_mask);
        t.stall = true;
        t.claimed = true;
    }
    let foreign = stall & en0 & !stall_mask;
    if foreign != 0 {
        io.wr(PMC_INTR_EN_CLEAR_STALL, foreign);
        t.foreign = foreign;
        t.claimed = true;
    }
    if p == 0 {
        return (t, io.failed());
    }
    t.claimed = true;
    let mut cleared = 0;
    for source in routing.sources().filter(|source| p & source.pmc != 0) {
        if shown & (1 << source.slot) == 0 {
            t.stuck |= source.pmc;
            continue;
        }
        io.wr(source.status, source.bit);
        // A refused acknowledgement leaves that source and every later one
        // unacknowledged: keep the slots already acknowledged, but do not
        // record a source whose clear write did not reach BAR0.
        if io.failed() {
            break;
        }
        t.slots |= 1 << source.slot;
        cleared |= source.pmc;
    }
    t.stuck &= !cleared;
    if t.stuck != 0 {
        io.wr(PMC_INTR_EN_CLEAR_NONSTALL, t.stuck);
        if io.failed() {
            // The enable clear did not reach BAR0: the bit is still enabled in
            // hardware, so do not commit its removal to the caller's mask.
            t.stuck = 0;
        }
    }
    (t, io.failed())
}

/// Hard-IRQ top half: reads both PMC trees, clears non-stall sources in `nonstall_mask`,
/// masks stuck non-stall bits, masks our GR stall bit for the thread, and masks foreign
/// enabled stall bits. Caller re-arms MSI (`MSI_REARM = 0`) after this returns.
pub fn top(io: &mut impl Bar0, routing: &Routing, nonstall_mask: u32, stall_mask: u32) -> Top {
    let (t, failed) = top_inner(io, routing, nonstall_mask, stall_mask);
    if failed {
        Top::default()
    } else {
        t
    }
}

/// Full top-half decision for `gp102_top`: services pending sources, re-arms MSI
/// (`MSI_REARM = 0`) only when BAR0 access succeeded without PRI/bus-loss errors, and returns
/// the decoded [`Top`] together with the IRQ outcome. A failed or PRI-error access before any
/// source is acknowledged returns `(Top::default(), IrqResult::None)` without writing
/// `MSI_REARM`. Once a slot or the stall bit has been acknowledged, a later servicing failure
/// keeps that work and returns `WakeThread` so the thread still receives it. If only the
/// `MSI_REARM` write fails, the sources already acknowledged by [`top_inner`] are kept: they
/// cannot fire again and no further BAR0 access is made.
pub fn top_irq(
    io: &mut impl Bar0,
    routing: &Routing,
    nonstall_mask: u32,
    stall_mask: u32,
    log_trip: bool,
) -> (Top, IrqResult) {
    let (t, failed) = top_inner(io, routing, nonstall_mask, stall_mask);
    if failed {
        return if t.slots != 0 || t.stall {
            (t, IrqResult::WakeThread)
        } else {
            (Top::default(), IrqResult::None)
        };
    }
    io.wr(MSI_REARM, 0);
    // A failed re-arm does not undo the source acknowledgements made above:
    // preserve the decoded work without touching BAR0 again.
    let action = if t.slots != 0 || t.stall || log_trip {
        IrqResult::WakeThread
    } else if t.claimed {
        IrqResult::Handled
    } else {
        IrqResult::None
    };
    (t, action)
}

pub fn rate_tick(start: u64, count: u32, now: u64, window_ns: u64, limit: u32) -> (u64, u32, bool) {
    if count == 0 || now < start || now - start >= window_ns {
        return (now, 1, false);
    }
    let count = count.saturating_add(1);
    (start, count, count > limit)
}

pub fn storm_tick(start: u64, count: u32, now: u64) -> (u64, u32, bool) {
    rate_tick(start, count, now, STORM_WINDOW_NS, STORM_LIMIT)
}

pub fn stall_tick(start: u64, count: u32, now: u64) -> (u64, u32, bool) {
    rate_tick(start, count, now, STORM_WINDOW_NS, STALL_LIMIT)
}

/// Packs GR `0x400124` and CE0..3 `0x10440c`, 6 bits each (bits 5:0 GR, 11:6 CE0 .. 29:24 CE3).
pub fn pack_source_enables(gr: u32, ce: [u32; 4]) -> u32 {
    (gr & 0x3f)
        | (ce[0] & 0x3f) << 6
        | (ce[1] & 0x3f) << 12
        | (ce[2] & 0x3f) << 18
        | (ce[3] & 0x3f) << 24
}

/// The slots of the engines in bits 14:0, [`SLOT_FIFO`] in bit 15, and the number of listeners above.
pub fn pack_seen(slots: u32, registered: u32) -> u32 {
    (slots & 0x7fff) | (slots >> SLOT_FIFO & 1) << 15 | registered.min(0xffff) << 16
}

/// Clears the PMC enable bits owned by this driver.
pub fn clear_owned(io: &mut impl Bar0, nonstall: u32, stall: u32) {
    if nonstall != 0 {
        io.wr(PMC_INTR_EN_CLEAR_NONSTALL, nonstall);
    }
    if stall != 0 {
        io.wr(PMC_INTR_EN_CLEAR_STALL, stall);
    }
}

/// Has PFIFO report the interrupt methods of channels in the non-stall tree, or nothing there any more.
pub fn report_channel_interrupts(io: &mut impl Bar0, on: bool) {
    io.wr(
        PFIFO_INTR_EN_NONSTALL,
        if on { PFIFO_INTR_0_CHANNEL_INTR } else { 0 },
    );
}

/// Has PFIFO report a PBDMA that waits with a software method ([`mode::SW_METHODS`]), or no PBDMA any more. Nothing else of
/// a PBDMA is reported: stock enables all (`0x4010c` = `0xfffff7ff`, `0x2140` = `0x7fffffff`), here only this one is serviced.
pub fn report_sw_methods(io: &mut impl Bar0, on: bool) {
    let count = pbdma_count(io.rd(PBDMA_COUNT_REG));
    let enables = (0..count)
        .map(|pbdma| PPBDMA_INTR_EN_0_BASE + pbdma * PPBDMA_STRIDE)
        .map(|enable| (enable, PPBDMA_INTR_0_DEVICE))
        .chain([(INTERRUPT_ENABLE, PFIFO_INTR_0_PBDMA_INTR)]);
    for (enable, bit) in enables {
        let word = io.rd(enable);
        if !io.failed() && !super::gr_golden::is_pri_error(word) {
            io.wr(enable, if on { word | bit } else { word & !bit });
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RearmState {
    pub on: bool,
    pub tripped: bool,
    pub lost: bool,
    pub stall_off: bool,
    /// A prior rearm wrote the owned stall enable and its compensating clear
    /// did not reach BAR0; the clear is retried before reporting settlement.
    pub clear_pending: bool,
}

/// Whether `rearm_stall` must clear owned enables again after writing `PMC_INTR_EN_SET_STALL`.
pub const fn rearm_needs_clear(state: RearmState) -> bool {
    !state.lost && (state.tripped || !state.on || state.stall_off || state.clear_pending)
}

/// Owned enable masks a trip, stop or storm guard requires cleared. A storm
/// guard (`stall_off`) closes only the GR stall source; a trip or stop clears
/// both owned enables. `lost` prohibits any MMIO.
const fn rearm_clear_masks(state: RearmState, owned_nonstall: u32, owned_stall: u32) -> (u32, u32) {
    if state.lost {
        (0, 0)
    } else if state.stall_off && state.on && !state.tripped {
        (0, owned_stall)
    } else if state.tripped || !state.on || state.stall_off {
        (owned_nonstall, owned_stall)
    } else {
        (0, 0)
    }
}

/// Re-enables a parked GR stall bit only once its PMC stall bit is clear, then re-checks the
/// live state so a concurrent storm trip, GR stall storm guard or `stop` cannot leave owned
/// enables armed. A `stall_off` re-check clears only the owned GR stall enable. A failed
/// compensating clear is recorded through `mark_clear_pending` and retried on the next call
/// before any settlement is reported; `lost` still prohibits MMIO.
/// Returns `true` when the bit is not left pending-parked.
pub fn rearm_stall(
    io: &mut impl Bar0,
    owned_nonstall: u32,
    owned_stall: u32,
    mut read_state: impl FnMut() -> RearmState,
    mut mark_unparked: impl FnMut(),
    mut mark_clear_pending: impl FnMut(bool),
) -> bool {
    let before = read_state();
    if owned_stall == 0 || before.lost {
        return true;
    }
    if before.clear_pending {
        let (nonstall, stall) = rearm_clear_masks(before, owned_nonstall, owned_stall);
        clear_owned(io, nonstall, stall);
        if io.failed() {
            return false;
        }
        mark_clear_pending(false);
        if !before.on || before.tripped || before.stall_off {
            return true;
        }
    }
    if !before.on || before.tripped || before.stall_off {
        return true;
    }
    let pending = io.rd(PMC_INTR_STALL);
    if super::gr_golden::is_pri_error(pending) || pending & owned_stall != 0 {
        return false;
    }
    mark_unparked();
    io.wr(PMC_INTR_EN_SET_STALL, owned_stall);
    if io.failed() {
        // The enable was refused; the caller restores parked state and retries.
        return false;
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    let after = read_state();
    if rearm_needs_clear(after) {
        let (nonstall, stall) = rearm_clear_masks(after, owned_nonstall, owned_stall);
        clear_owned(io, nonstall, stall);
        if io.failed() {
            // The compensating clear did not reach BAR0: keep the rearm
            // obligation so the caller restores the parked state and retries.
            mark_clear_pending(true);
            return false;
        }
    }
    true
}

/// Minimum interval between parked GR stall rechecks (`100 ms`, matching `STORM_WINDOW_NS`).
pub const STALL_RECHECK_INTERVAL_NS: u64 = STORM_WINDOW_NS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParkedStallState {
    pub rearm: RearmState,
    pub parked: bool,
    pub deferred: bool,
    pub pending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParkedRecheck {
    /// Not eligible (not parked, active/deferred service in flight, stopped, lost, storm-tripped,
    /// or GR stall disabled).
    Skipped,
    /// Parked, but within [`STALL_RECHECK_INTERVAL_NS`] of the previous recheck.
    RateLimited,
    /// Checked `PMC_INTR_STALL` and the bit is still pending (or read `u32::MAX`); stays parked.
    StillPending,
    /// Checked `PMC_INTR_STALL`, found the bit clear, and re-enabled it.
    Rearmed,
}

/// Whether a parked GR stall recheck is due given the previous check timestamp (`None` before the
/// first check) and current monotonic time `now_ns`.
pub const fn stall_recheck_due(last_ns: Option<u64>, now_ns: u64, interval_ns: u64) -> bool {
    match last_ns {
        None => true,
        Some(last) => now_ns < last || now_ns - last >= interval_ns,
    }
}

/// Rate-limited recheck of a parked GR stall source.
///
/// When parked with no active/deferred service in flight, the vector is on and not lost or
/// storm-tripped (`tripped` or `stall_off`), and [`STALL_RECHECK_INTERVAL_NS`] has elapsed since
/// `last_check_ns`:
/// - records `now_ns` in `*last_check_ns`;
/// - re-arms the GR stall bit via [`rearm_stall`] if `PMC_INTR_STALL` no longer shows it pending,
///   calling `set_parked(false)` before enabling;
/// - if `PMC_INTR_STALL` is still pending (or `u32::MAX`), leaves the bit parked;
/// - if `stall_off` flipped `true` concurrently with the enable write, calls `set_parked(true)`;
///   [`rearm_stall`] has already cleared `owned_stall` so the GR stall storm guard is never
///   bypassed.
pub fn recheck_parked_stall(
    io: &mut impl Bar0,
    owned_nonstall: u32,
    owned_stall: u32,
    last_check_ns: &mut Option<u64>,
    now_ns: u64,
    mut read_state: impl FnMut() -> ParkedStallState,
    mut set_parked: impl FnMut(bool),
    mark_clear_pending: impl FnMut(bool),
) -> ParkedRecheck {
    let before = read_state();
    if owned_stall == 0
        || before.rearm.lost
        || (!before.rearm.clear_pending
            && (!before.parked
                || before.deferred
                || before.pending
                || before.rearm.stall_off
                || !before.rearm.on
                || before.rearm.tripped))
    {
        return ParkedRecheck::Skipped;
    }
    if !stall_recheck_due(*last_check_ns, now_ns, STALL_RECHECK_INTERVAL_NS) {
        return ParkedRecheck::RateLimited;
    }
    *last_check_ns = Some(now_ns);
    let mut after = before;
    let mut unparked = false;
    let rearmed = rearm_stall(
        io,
        owned_nonstall,
        owned_stall,
        || {
            after = read_state();
            after.rearm
        },
        || {
            unparked = true;
            set_parked(false);
        },
        mark_clear_pending,
    );
    if !rearmed {
        if unparked {
            set_parked(true);
        }
        return ParkedRecheck::StillPending;
    }
    if !unparked {
        return ParkedRecheck::Skipped;
    }
    if after.rearm.stall_off {
        set_parked(true);
        return ParkedRecheck::Skipped;
    }
    if !after.rearm.on || after.rearm.tripped || after.rearm.lost {
        return ParkedRecheck::Skipped;
    }
    ParkedRecheck::Rearmed
}

#[cfg(test)]
#[path = "gp102_nonstall_tests.rs"]
mod tests;
