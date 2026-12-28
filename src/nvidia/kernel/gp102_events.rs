//! GP102 engine interrupts for the Pascal runtime on an MSI vector of the GPU's own.
//!
//! Adapted from dcr000's GP100 fix (`c32b2ccf`). Between `activate_legacy_runtime` and
//! `deactivate_runtime_checked` in `adapter_start.rs` (`serve_gp107_runtime`, GP102 only):
//! - allocates one MSI vector (`nv_rs_irq_prepare`);
//! - enables PMC non-stall bits for GR and CE0..3 (`0x164`) and, with `gp102_events` bit 1,
//!   GR's PMC stall bit (`0x160`);
//! - top half clears non-stall sources, posts them through the fast non-stall table (leaving
//!   only its remainder for the IRQ thread), masks GR's stall bit and foreign enabled stall
//!   bits, and re-arms MSI (`0x88704 = 0`);
//! - `stop` closes the vector; the slot itself is freed by `release_stopped`, which
//!   `deactivate_runtime_checked` calls under the node lock the deferred worker runs under;
//! - IRQ thread runs `rmapi_node::service_gpu_interrupts` under a tried RM API node lock,
//!   re-enables GR's stall bit once clear, and posts non-stall slots via
//!   `nv_rs_rmapi_engine_events`.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use crate::ga10x_gsp;
use crate::irq::{IrqCallbacks, HANDLED, MSI, NONE, WAKE_THREAD};
use nv_rs_core::gpu::gp102_nonstall::{self as ns, flags, mode, note, Bar0, Routing};

unsafe extern "C" {
    fn nv_rs_irq_prepare(
        pci: *mut c_void,
        allowed: u32,
        max_vectors: u32,
        ops: *const IrqCallbacks,
        ctx: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_arm(irq: *mut c_void) -> i32;
    fn nv_rs_irq_close(irq: *mut c_void) -> i32;
    fn nv_rs_pci_read32_irq(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32_irq(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32;
    fn nv_rs_rmapi_engine_events(gpu: u32, mask: u32) -> i32;
    fn nv_rs_rmapi_engine_events_later();
    fn nv_rs_rmapi_node_trylock() -> i32;
    fn nv_rs_rmapi_node_unlock();
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_gp102_events() -> u32;
    fn nv_rs_gp102_events_lock() -> usize;
    fn nv_rs_gp102_events_unlock(flags: usize);
}

/// Leaf `spin_lock_irqsave` guard serializing the retained-close reset with
/// deferred rearm/recheck passes. Never held across `nv_rs_irq_*`,
/// `nv_rs_rmapi_*`, logging, or sleeps.
struct EventsLock(usize);

impl EventsLock {
    fn acquire() -> Self {
        // SAFETY: `nv_rs_gp102_events_lock` acquires the leaf `gp102_events_lock`
        // via `spin_lock_irqsave` and returns saved IRQ flags for `Drop`.
        Self(unsafe { nv_rs_gp102_events_lock() })
    }
}

impl Drop for EventsLock {
    fn drop(&mut self) {
        // SAFETY: `self.0` holds the IRQ flags returned by `nv_rs_gp102_events_lock`.
        unsafe { nv_rs_gp102_events_unlock(self.0) };
    }
}

const ENODEV: i32 = -19;
const LOCK_TRIES: u32 = 2000;
const MAX_GP102: usize = 8;

struct Io {
    pci: *mut c_void,
    /// An access was refused (the device is gone). Reads then return all ones.
    failed: bool,
}

impl Io {
    fn new(pci: *mut c_void) -> Self {
        Self { pci, failed: false }
    }
}

impl Bar0 for Io {
    fn rd(&mut self, offset: u32) -> u32 {
        if self.failed {
            return u32::MAX;
        }
        let mut v = u32::MAX;
        // SAFETY: `self.pci` is the live GPU device pointer this slot was started with;
        // the C helper writes only into the stack `v` and returns an error for a gone device.
        self.failed |= unsafe { nv_rs_pci_read32_irq(self.pci, u64::from(offset), &mut v) } != 0;
        v
    }
    fn wr(&mut self, offset: u32, value: u32) {
        if self.failed {
            return;
        }
        // SAFETY: `self.pci` is the live GPU device pointer this slot was started with;
        // the C helper validates the register access before issuing the store.
        self.failed |= unsafe { nv_rs_pci_write32_irq(self.pci, u64::from(offset), value) } != 0;
    }
    fn failed(&self) -> bool {
        self.failed
    }
}

/// One GP102's interrupt state. The hard-IRQ handler, the IRQ thread, the deferred worker and
/// `start`/`stop` all hold shared references to a slot at the same time, so every field is an
/// atomic and nothing ever forms a `&mut Entry`.
struct Entry {
    pci: AtomicPtr<c_void>,
    irq: AtomicPtr<c_void>,
    gpu: AtomicU32,
    gr_bit: AtomicU32,
    ce_bit: [AtomicU32; ns::MAX_LCE],
    owned_nonstall: AtomicU32,
    owned_stall: AtomicU32,
    nonstall: AtomicU32,
    on: AtomicBool,
    lost: AtomicBool,
    /// Stopped with its interrupt closed; the slot is freed by `release_stopped`.
    closed: AtomicBool,
    /// A previous `nv_rs_irq_close` failed and the handle is kept for retry.
    close_pending: AtomicBool,
    pending: AtomicU32,
    stall_pending: AtomicBool,
    stall_deferred: AtomicBool,
    /// A stall service pass is running in the IRQ thread or deferred retry;
    /// `recheck_parked_stall` treats it as deferred so the GR stall stays masked.
    stall_in_flight: AtomicBool,
    stall_parked: AtomicBool,
    stall_clear_pending: AtomicBool,
    stall_rearm_busy: AtomicBool,
    stall_requeues: AtomicU32,
    stall_recheck_ns: AtomicU64,
    stall_off: AtomicBool,
    stall_win_start: AtomicU64,
    stall_win_count: AtomicU32,
    tripped: AtomicBool,
    /// A storm trip's owned-enable clear write was refused and must be retried
    /// on later passes and at stop.
    storm_clear_pending: AtomicBool,
    trip_logged: AtomicBool,
    first_logged: AtomicBool,
    win_start: AtomicU64,
    win_count: AtomicU32,
    stuck: AtomicU32,
    foreign: AtomicU32,
    flags: AtomicU32,
    seen: AtomicU32,
    registered: AtomicU32,
    irqs: AtomicU64,
    posts: AtomicU64,
    stall_serviced: AtomicU64,
}

struct Table([UnsafeCell<Entry>; MAX_GP102]);
// SAFETY: every `Entry` field is an atomic and callers only form shared `&Entry`
// references; the `UnsafeCell` exists solely to construct the static table.
unsafe impl Sync for Table {}

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY: UnsafeCell<Entry> = UnsafeCell::new(Entry {
    pci: AtomicPtr::new(core::ptr::null_mut()),
    irq: AtomicPtr::new(core::ptr::null_mut()),
    gpu: AtomicU32::new(0),
    gr_bit: AtomicU32::new(Routing::NONE.gr_bit),
    ce_bit: [const { AtomicU32::new(u32::MAX) }; ns::MAX_LCE],
    owned_nonstall: AtomicU32::new(0),
    owned_stall: AtomicU32::new(0),
    nonstall: AtomicU32::new(0),
    on: AtomicBool::new(false),
    lost: AtomicBool::new(false),
    closed: AtomicBool::new(false),
    close_pending: AtomicBool::new(false),
    pending: AtomicU32::new(0),
    stall_pending: AtomicBool::new(false),
    stall_deferred: AtomicBool::new(false),
    stall_in_flight: AtomicBool::new(false),
    stall_parked: AtomicBool::new(false),
    stall_clear_pending: AtomicBool::new(false),
    stall_rearm_busy: AtomicBool::new(false),
    stall_requeues: AtomicU32::new(0),
    stall_recheck_ns: AtomicU64::new(0),
    stall_off: AtomicBool::new(false),
    stall_win_start: AtomicU64::new(0),
    stall_win_count: AtomicU32::new(0),
    tripped: AtomicBool::new(false),
    storm_clear_pending: AtomicBool::new(false),
    trip_logged: AtomicBool::new(false),
    first_logged: AtomicBool::new(false),
    win_start: AtomicU64::new(0),
    win_count: AtomicU32::new(0),
    stuck: AtomicU32::new(0),
    foreign: AtomicU32::new(0),
    flags: AtomicU32::new(0),
    seen: AtomicU32::new(0),
    registered: AtomicU32::new(0),
    irqs: AtomicU64::new(0),
    posts: AtomicU64::new(0),
    stall_serviced: AtomicU64::new(0),
});
static GP102: Table = Table([EMPTY; MAX_GP102]);

fn sat(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

struct RearmGuard<'a>(&'a AtomicBool);

impl Drop for RearmGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Marks a stall service pass as in flight so `recheck_parked_stall` keeps the
/// GR stall bit masked until `service_gpu_interrupts` has returned.
struct StallInFlightGuard<'a>(&'a AtomicBool);

impl<'a> StallInFlightGuard<'a> {
    fn enter(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for StallInFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Entry {
    fn pci(&self) -> *mut c_void {
        self.pci.load(Ordering::Acquire)
    }

    fn owned_nonstall(&self) -> u32 {
        self.owned_nonstall.load(Ordering::Acquire)
    }

    fn owned_stall(&self) -> u32 {
        self.owned_stall.load(Ordering::Acquire)
    }

    fn routing(&self) -> Routing {
        let mut routing = Routing::NONE;
        routing.gr_bit = self.gr_bit.load(Ordering::Acquire);
        for (bit, slot) in routing.ce_bit.iter_mut().zip(self.ce_bit.iter()) {
            *bit = slot.load(Ordering::Acquire);
        }
        routing
    }

    fn set_routing(&self, routing: &Routing) {
        self.gr_bit.store(routing.gr_bit, Ordering::Release);
        for (slot, bit) in self.ce_bit.iter().zip(routing.ce_bit.iter()) {
            slot.store(*bit, Ordering::Release);
        }
    }

    fn clear_owned(&self, io: &mut Io) {
        ns::clear_owned(io, self.owned_nonstall(), self.owned_stall());
    }

    /// Clears the owned enables after a storm trip, recording a refused write
    /// as a pending obligation for the next pass or `stop`.
    fn clear_owned_for_storm(&self, io: &mut Io) {
        self.clear_owned(io);
        self.storm_clear_pending
            .store(io.failed(), Ordering::Release);
    }

    fn service_stall(&self) {
        let _in_flight = StallInFlightGuard::enter(&self.stall_in_flight);
        let gpu = self.gpu.load(Ordering::Acquire);
        for _ in 0..ns::MAX_STALL_RETRIES {
            if self.stall_off.load(Ordering::Acquire)
                || !self.on.load(Ordering::Acquire)
                || self.tripped.load(Ordering::Acquire)
            {
                return;
            }
            let (start, count, trip) = ns::stall_tick(
                self.stall_win_start.load(Ordering::Relaxed),
                self.stall_win_count.load(Ordering::Relaxed),
                ga10x_gsp::now_ns(),
            );
            self.stall_win_start.store(start, Ordering::Relaxed);
            self.stall_win_count.store(count, Ordering::Relaxed);
            if trip {
                self.stall_off.store(true, Ordering::Release);
                self.stall_parked.store(true, Ordering::Release);
                self.flags.fetch_or(flags::STALL_STORM, Ordering::Relaxed);
                Io::new(self.pci()).wr(ns::PMC_INTR_EN_CLEAR_STALL, self.owned_stall());
                ga10x_gsp::error(
                    self.pci(),
                    b"gp102 events: GR stall service rate limit, off (GPU, limit, window ns, 0)\0",
                    u64::from(gpu),
                    u64::from(ns::STALL_LIMIT),
                    ns::STORM_WINDOW_NS,
                    0,
                );
                return;
            }
            let mut tries = 0u32;
            loop {
                if !self.on.load(Ordering::Acquire) || self.tripped.load(Ordering::Acquire) {
                    return;
                }
                // SAFETY: the C `trylock` takes the RM API node lock and returns nonzero
                // only when this thread now owns it; the paired service/unlock holds it.
                if unsafe { nv_rs_rmapi_node_trylock() } != 0 {
                    if !self.on.load(Ordering::Acquire) || self.tripped.load(Ordering::Acquire) {
                        // A storm guard that trips while waiting or right after the lock is
                        // acquired stops the service; release the lock and let the caller run
                        // its rearm path.
                        // SAFETY: the RM API node lock is held above.
                        unsafe { nv_rs_rmapi_node_unlock() };
                        return;
                    }
                    // SAFETY: the RM API node lock is held above, `gpu` is this slot's
                    // registered GPU id, and the unlock releases the same lock.
                    unsafe {
                        crate::rmapi_node::service_gpu_interrupts(gpu);
                        nv_rs_rmapi_node_unlock();
                    }
                    self.stall_serviced.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                tries += 1;
                if tries > LOCK_TRIES {
                    self.flags.fetch_or(flags::STALL_LOCK_BUSY, Ordering::Relaxed);
                    self.stall_parked.store(true, Ordering::Release);
                    self.stall_deferred.store(true, Ordering::Release);
                    // SAFETY: schedules the kernel deferred worker and holds no Rust
                    // reference across the call.
                    unsafe { nv_rs_rmapi_engine_events_later() };
                    return;
                }
                ga10x_gsp::sleep_us(75);
            }
            self.stall_parked.store(true, Ordering::Release);
            if self.rearm_stall() {
                return;
            }
        }
        self.settle_stall();
    }

    /// After a service pass: re-enable the GR stall bit, or, while it is still pending, queue
    /// another deferred pass (`retry`). Once deferred retries are exhausted the bit stays parked
    /// until either another interrupt wakes `gp102_thread` or `recheck_parked_stall` observes it
    /// clear from the runtime wake loop.
    fn settle_stall(&self) {
        if self.rearm_stall() {
            return;
        }
        match ns::stall_requeue(self.stall_requeues.load(Ordering::Acquire)) {
            Some(count) => {
                self.stall_requeues.store(count, Ordering::Release);
                self.stall_deferred.store(true, Ordering::Release);
                // SAFETY: schedules the kernel deferred worker and holds no Rust
                // reference across the call.
                unsafe { nv_rs_rmapi_engine_events_later() };
            }
            None => {
                self.flags.fetch_or(flags::STALL_PARKED, Ordering::Relaxed);
            }
        }
    }

    fn try_lock_rearm(&self) -> Option<RearmGuard<'_>> {
        if self.stall_rearm_busy.swap(true, Ordering::Acquire) {
            None
        } else {
            Some(RearmGuard(&self.stall_rearm_busy))
        }
    }

    fn rearm_state(&self) -> ns::RearmState {
        ns::RearmState {
            on: self.on.load(Ordering::Acquire),
            tripped: self.tripped.load(Ordering::Acquire),
            lost: self.lost.load(Ordering::Acquire),
            // Re-checked after the enable write so a storm guard that lands mid-rearm clears
            // the owned GR stall enable again.
            stall_off: self.stall_off.load(Ordering::Acquire),
            clear_pending: self.stall_clear_pending.load(Ordering::Acquire),
            service_active: self.stall_deferred.load(Ordering::Acquire)
                || self.stall_in_flight.load(Ordering::Acquire)
                || self.stall_pending.load(Ordering::Acquire),
        }
    }

    fn set_stall_parked(&self, parked: bool) {
        self.stall_parked.store(parked, Ordering::Release);
    }

    /// Re-enables a parked GR stall bit only once its PMC stall bit is clear.
    /// Returns `true` when the bit is not left pending-parked.
    fn rearm_stall(&self) -> bool {
        let _lock = EventsLock::acquire();
        let pending_clear = self.stall_clear_pending.load(Ordering::Acquire);
        if !pending_clear
            && (!self.stall_parked.load(Ordering::Acquire)
                || self.stall_off.load(Ordering::Acquire))
        {
            return true;
        }
        let Some(_guard) = self.try_lock_rearm() else {
            return !self.stall_parked.load(Ordering::Acquire);
        };
        let pending_clear = self.stall_clear_pending.load(Ordering::Acquire);
        if !pending_clear
            && (!self.stall_parked.load(Ordering::Acquire)
                || self.stall_off.load(Ordering::Acquire))
        {
            return true;
        }
        let mut io = Io::new(self.pci());
        let mut unparked = false;
        let rearmed = ns::rearm_stall(
            &mut io,
            self.owned_nonstall(),
            self.owned_stall(),
            || self.rearm_state(),
            || {
                unparked = true;
                self.set_stall_parked(false);
            },
            |pending| self.stall_clear_pending.store(pending, Ordering::Release),
        );
        if !rearmed {
            // A refused enable, a fresh GR stall that arrived at the enable write,
            // or a compensating clear that did not reach BAR0: keep the entry
            // parked so the next interrupt or periodic recheck retries it,
            // preserving the retry count so an exhausted limit stays enforced.
            self.set_stall_parked(true);
        }
        if rearmed && unparked {
            // Reset retries only after the stall-enable write and its
            // settlement succeeded; a refused write kept the count above.
            self.stall_requeues.store(0, Ordering::Release);
        }
        rearmed
    }

    fn recheck_parked_stall(&self) {
        let _lock = EventsLock::acquire();
        if !self.stall_parked.load(Ordering::Acquire) {
            return;
        }
        let Some(_guard) = self.try_lock_rearm() else {
            return;
        };
        let prev = match self.stall_recheck_ns.load(Ordering::Relaxed) {
            0 => None,
            ts => Some(ts),
        };
        let mut last = prev;
        let mut io = Io::new(self.pci());
        let outcome = ns::recheck_parked_stall(
            &mut io,
            self.owned_nonstall(),
            self.owned_stall(),
            &mut last,
            ga10x_gsp::now_ns(),
            || ns::ParkedStallState {
                rearm: self.rearm_state(),
                parked: self.stall_parked.load(Ordering::Acquire),
                deferred: self.stall_deferred.load(Ordering::Acquire)
                    || self.stall_in_flight.load(Ordering::Acquire),
                pending: self.stall_pending.load(Ordering::Acquire),
            },
            |parked| self.set_stall_parked(parked),
            |pending| self.stall_clear_pending.store(pending, Ordering::Release),
        );
        if outcome == ns::ParkedRecheck::Rearmed {
            self.stall_requeues.store(0, Ordering::Release);
        }
        if last != prev {
            if let Some(ts) = last {
                self.stall_recheck_ns.store(ts.max(1), Ordering::Relaxed);
            }
        }
    }

    fn post(&self) {
        let gpu = self.gpu.load(Ordering::Acquire);
        let mut tries = 0u32;
        loop {
            let p = self.pending.swap(0, Ordering::AcqRel);
            if p == 0 {
                return;
            }
            // SAFETY: `gpu` is this slot's registered GPU id and `p` is a non-zero
            // pending slot mask; the C helper posts those slots and returns their count.
            let n = unsafe { nv_rs_rmapi_engine_events(gpu, p) };
            if n >= 0 {
                self.posts.fetch_add(1, Ordering::Relaxed);
                self.registered.fetch_max(n as u32, Ordering::Relaxed);
                if !self.first_logged.swap(true, Ordering::AcqRel) {
                    ga10x_gsp::note(
                        self.pci(),
                        b"gp102 events: first post (GPU, slots, registered, interrupts)\0",
                        u64::from(gpu),
                        u64::from(p),
                        n as u64,
                        self.irqs.load(Ordering::Relaxed),
                    );
                }
                continue;
            }
            self.pending.fetch_or(p, Ordering::AcqRel);
            tries += 1;
            if !self.on.load(Ordering::Acquire) {
                return;
            }
            if tries > LOCK_TRIES {
                self.flags.fetch_or(flags::POST_DEFERRED, Ordering::Relaxed);
                // SAFETY: schedules the kernel deferred worker and holds no Rust
                // reference across the call.
                unsafe { nv_rs_rmapi_engine_events_later() };
                return;
            }
            ga10x_gsp::sleep_us(75);
        }
    }
}

unsafe extern "C" fn gp102_mask(ctx: *mut c_void) -> i32 {
    // SAFETY: `ctx` is the `&'static Entry` passed to `nv_rs_irq_prepare` and the
    // callback runs only while the interrupt vector references that slot.
    unsafe {
        let e = &*ctx.cast::<Entry>();
        e.on.store(false, Ordering::SeqCst);
        if e.lost.load(Ordering::Acquire) {
            return 0;
        }
        let mut io = Io::new(e.pci());
        e.clear_owned(&mut io);
        // A refused enable clear leaves the owned PMC sources enabled: report it
        // so the IRQ owner keeps the handle and retries the mask.
        if io.failed() { ENODEV } else { 0 }
    }
}

unsafe extern "C" fn gp102_unmask(ctx: *mut c_void) -> i32 {
    // SAFETY: `ctx` is the `&'static Entry` passed to `nv_rs_irq_prepare` and the
    // callback runs only while the interrupt vector references that slot.
    unsafe {
        let e = &*ctx.cast::<Entry>();
        let m = e.nonstall.load(Ordering::Acquire);
        if e.tripped.load(Ordering::Acquire) || m | e.owned_stall() == 0 {
            return ENODEV;
        }
        e.on.store(true, Ordering::Release);
        let mut io = Io::new(e.pci());
        io.wr(ns::MSI_REARM, 0);
        if m != 0 {
            io.wr(ns::PMC_INTR_EN_SET_NONSTALL, m);
        }
        let stall = e.owned_stall();
        if stall != 0
            && !e.stall_parked.load(Ordering::Acquire)
            && !e.stall_off.load(Ordering::Acquire)
        {
            io.wr(ns::PMC_INTR_EN_SET_STALL, stall);
        }
        if io.failed {
            // Nothing was enabled on a device that went away; `nv_rs_irq_arm` masks and disarms.
            return ENODEV;
        }
        0
    }
}

unsafe extern "C" fn gp102_top(ctx: *mut c_void, _vector: u32) -> u32 {
    // SAFETY: `ctx` is the `&'static Entry` passed to `nv_rs_irq_prepare` and the
    // hard-IRQ callback runs only while the interrupt vector references that slot.
    unsafe {
        let e = &*ctx.cast::<Entry>();
        let pci = e.pci();
        if pci.is_null() {
            return NONE;
        }
        let mut io = Io::new(pci);
        e.irqs.fetch_add(1, Ordering::Relaxed);
        let (start, count, trip) = ns::storm_tick(
            e.win_start.load(Ordering::Relaxed),
            e.win_count.load(Ordering::Relaxed),
            ga10x_gsp::now_ns(),
        );
        e.win_start.store(start, Ordering::Relaxed);
        e.win_count.store(count, Ordering::Relaxed);
        if trip && !e.tripped.swap(true, Ordering::SeqCst) {
            e.clear_owned_for_storm(&mut io);
            e.nonstall.store(0, Ordering::Release);
            e.flags.fetch_or(flags::TRIPPED, Ordering::Relaxed);
        } else if e.tripped.load(Ordering::Acquire)
            && e.storm_clear_pending.load(Ordering::Acquire)
        {
            e.clear_owned_for_storm(&mut io);
        }
        let (nonstall, stall) = if e.tripped.load(Ordering::Acquire) {
            (0, 0)
        } else if e.stall_off.load(Ordering::Acquire) {
            (e.nonstall.load(Ordering::Acquire), 0)
        } else {
            (e.nonstall.load(Ordering::Acquire), e.owned_stall())
        };
        let log_trip = e.tripped.load(Ordering::Acquire) && !e.trip_logged.load(Ordering::Acquire);
        let (t, action) = ns::top_irq(&mut io, &e.routing(), nonstall, stall, log_trip);
        if t.stuck != 0 {
            e.nonstall.fetch_and(!t.stuck, Ordering::AcqRel);
            e.stuck.fetch_or(t.stuck, Ordering::Relaxed);
        }
        if t.foreign != 0 {
            e.foreign.fetch_or(t.foreign, Ordering::Relaxed);
        }
        if t.slots != 0 {
            let rem =
                crate::ga10x_events::fast_post_nonstall(e.gpu.load(Ordering::Acquire), t.slots);
            if rem != t.slots {
                e.posts.fetch_add(1, Ordering::Relaxed);
            }
            if rem != 0 {
                e.pending.fetch_or(rem, Ordering::AcqRel);
            }
            e.seen.fetch_or(t.slots, Ordering::Relaxed);
        }
        if t.stall {
            e.stall_pending.store(true, Ordering::Release);
        }
        match action {
            ns::IrqResult::WakeThread => WAKE_THREAD,
            ns::IrqResult::Handled => HANDLED,
            ns::IrqResult::None => NONE,
        }
    }
}

unsafe extern "C" fn gp102_thread(ctx: *mut c_void, _vector: u32) {
    // SAFETY: `ctx` is the `&'static Entry` passed to `nv_rs_irq_prepare` and the
    // threaded callback runs only while the interrupt vector references that slot.
    unsafe {
        let e = &*ctx.cast::<Entry>();
        if e.tripped.load(Ordering::Acquire) {
            if e.storm_clear_pending.load(Ordering::Acquire) {
                let mut io = Io::new(e.pci());
                e.clear_owned_for_storm(&mut io);
            }
            if e.pending.load(Ordering::Acquire) != 0 {
                // SAFETY: schedules the kernel deferred worker and holds no Rust
                // reference across the call.
                unsafe { nv_rs_rmapi_engine_events_later() };
            }
            if !e.trip_logged.swap(true, Ordering::AcqRel) {
                ga10x_gsp::error(
                    e.pci(),
                    b"gp102 events: storm guard tripped, all off (GPU, interrupts, limit, window ns)\0",
                    u64::from(e.gpu.load(Ordering::Relaxed)),
                    e.irqs.load(Ordering::Relaxed),
                    u64::from(ns::STORM_LIMIT),
                    ns::STORM_WINDOW_NS,
                );
            }
            return;
        }
        if e.stall_pending.swap(false, Ordering::AcqRel) {
            e.service_stall();
        }
        if e.on.load(Ordering::Acquire) {
            e.post();
        }
        // The deferred stall service owns the rearm until it completes. Keep
        // the GR stall bit parked while that service is queued or in flight; its
        // own settle/recheck path re-arms once the pass returns.
        let deferred_service = e.stall_deferred.load(Ordering::Acquire)
            || e.stall_in_flight.load(Ordering::Acquire);
        if deferred_service {
            e.set_stall_parked(true);
        }
        if deferred_service || !e.rearm_stall() {
            e.flags.fetch_or(flags::STALL_PARKED, Ordering::Relaxed);
        }
    }
}

static GP102_OPS: IrqCallbacks = IrqCallbacks {
    mask: gp102_mask,
    unmask: gp102_unmask,
    top: gp102_top,
    thread: gp102_thread,
};

fn find(pci: *mut c_void) -> Option<&'static Entry> {
    GP102
        .0
        .iter()
        // SAFETY: the static table entries live for the program lifetime and are
        // only read as shared references; all fields are atomic.
        .map(|cell| unsafe { &*cell.get() })
        .find(|e| e.pci.load(Ordering::Acquire) == pci)
}

fn claim(pci: *mut c_void) -> Option<&'static Entry> {
    for cell in GP102.0.iter() {
        // SAFETY: the static table entries live for the program lifetime and are
        // only read as shared references; all fields are atomic.
        let e = unsafe { &*cell.get() };
        if e.pci
            .compare_exchange(
                core::ptr::null_mut(),
                pci,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            return Some(e);
        }
    }
    None
}

fn reset(e: &Entry) {
    e.irq.store(core::ptr::null_mut(), Ordering::Relaxed);
    e.gpu.store(0, Ordering::Relaxed);
    e.set_routing(&Routing::NONE);
    e.owned_nonstall.store(0, Ordering::Relaxed);
    e.owned_stall.store(0, Ordering::Relaxed);
    e.nonstall.store(0, Ordering::Relaxed);
    e.on.store(false, Ordering::Relaxed);
    e.lost.store(false, Ordering::Relaxed);
    e.closed.store(false, Ordering::Relaxed);
    e.pending.store(0, Ordering::Relaxed);
    e.stall_pending.store(false, Ordering::Relaxed);
    e.stall_deferred.store(false, Ordering::Relaxed);
    e.stall_in_flight.store(false, Ordering::Relaxed);
    e.stall_parked.store(false, Ordering::Relaxed);
    e.stall_clear_pending.store(false, Ordering::Relaxed);
    e.stall_rearm_busy.store(false, Ordering::Relaxed);
    e.stall_requeues.store(0, Ordering::Relaxed);
    e.stall_recheck_ns.store(0, Ordering::Relaxed);
    e.stall_off.store(false, Ordering::Relaxed);
    e.stall_win_start.store(0, Ordering::Relaxed);
    e.stall_win_count.store(0, Ordering::Relaxed);
    e.tripped.store(false, Ordering::Relaxed);
    e.storm_clear_pending.store(false, Ordering::Relaxed);
    e.trip_logged.store(false, Ordering::Relaxed);
    e.first_logged.store(false, Ordering::Relaxed);
    e.win_start.store(0, Ordering::Relaxed);
    e.win_count.store(0, Ordering::Relaxed);
    e.stuck.store(0, Ordering::Relaxed);
    e.foreign.store(0, Ordering::Relaxed);
    e.flags.store(0, Ordering::Relaxed);
    e.close_pending.store(false, Ordering::Relaxed);
    e.seen.store(0, Ordering::Relaxed);
    e.registered.store(0, Ordering::Relaxed);
    e.irqs.store(0, Ordering::Relaxed);
    e.posts.store(0, Ordering::Relaxed);
    e.stall_serviced.store(0, Ordering::Relaxed);
}

fn release(e: &Entry) {
    reset(e);
    e.pci.store(core::ptr::null_mut(), Ordering::Release);
}

fn errno_note(rc: i32) -> u32 {
    0x8000_0000 | rc.unsigned_abs()
}

#[inline(never)]
pub(crate) fn start(pci: *mut c_void) {
    if pci.is_null() {
        return;
    }
    // SAFETY: reads the module parameter through a lock-free C accessor.
    let want = unsafe { nv_rs_gp102_events() };
    if want & (mode::NONSTALL | mode::GR_STALL) == 0 {
        // SAFETY: `pci` is the caller's live device pointer and the note only records it.
        unsafe { nv_rs_bringup_note(pci, note::START, 1) };
        return;
    }
    // SAFETY: `pci` is the live device pointer passed by the GPU owner.
    let gpu = unsafe { nv_rs_pci_gpu_id(pci) };
    if gpu == u32::MAX {
        // SAFETY: `pci` is the live device pointer and the note only records it.
        unsafe { nv_rs_bringup_note(pci, note::START, errno_note(ENODEV)) };
        return;
    }
    if let Some(e) = find(pci) {
        if !e.close_pending.load(Ordering::Acquire) {
            return;
        }
        // A previous close failed and retained the handle: retry it before
        // reusing the slot so events can be rearmed on the next open. The
        // node lock (the deferred worker's lock) serializes the close/reset
        // with `retry`, and `EventsLock` serializes the slot reset with any
        // concurrent rearm/recheck pass.
        let mut close_failed = 0i32;
        // SAFETY: `start` runs under `nv_rs_rm_api_lock`; releasing it around
        // the node lock preserves lock ordering and keeps teardown deadlock-free.
        unsafe {
            crate::rmapi_node::with_rmapi_node_lock_from_api(&mut || {
                let irq = e.irq.load(Ordering::Acquire);
                if !irq.is_null() {
                    let was_on = {
                        let _lock = EventsLock::acquire();
                        let was_on = e.on.load(Ordering::Acquire);
                        // Keep the retained slot inactive while close is retried.
                        e.on.store(false, Ordering::Release);
                        was_on
                    };
                    // SAFETY: `irq` was published by `start` and never closed because
                    // the previous `nv_rs_irq_close` failed.
                    let closed = nv_rs_irq_close(irq);
                    if closed != 0 {
                        let _lock = EventsLock::acquire();
                        if was_on {
                            // A failed close retains the registration and its rollback unmask in
                            // place; restore the retained slot's active state so top/unmask/retry
                            // agree with the still-armed interrupt.
                            e.on.store(true, Ordering::Release);
                        }
                        close_failed = closed;
                        return;
                    }
                    let _lock = EventsLock::acquire();
                    e.irq.store(core::ptr::null_mut(), Ordering::Release);
                }
                let _lock = EventsLock::acquire();
                e.close_pending.store(false, Ordering::Release);
                release(e);
            });
        }
        if close_failed != 0 {
            // SAFETY: `pci` is the live device pointer and the note only records it.
            unsafe { nv_rs_bringup_note(pci, note::START, errno_note(close_failed)) };
            return;
        }
    }
    let Some(e) = claim(pci) else {
        // SAFETY: `pci` is the live device pointer and the note only records it.
        unsafe { nv_rs_bringup_note(pci, note::START, 3) };
        return;
    };
    reset(e);
    e.gpu.store(gpu, Ordering::Release);
    let mut io = Io::new(pci);
    let routing = match Routing::from_ptop(|i| io.rd(ns::PTOP_DEVICE_INFO + 4 * i), ns::GP102_CE_PRESENT) {
        Some(r) if !io.failed() => r,
        _ => {
            // SAFETY: `pci` is the live device pointer and the note only records it.
            unsafe { nv_rs_bringup_note(pci, note::START, 4) };
            release(e);
            return;
        }
    };
    e.set_routing(&routing);
    let owned_nonstall = if want & mode::NONSTALL != 0 {
        routing.nonstall_mask()
    } else {
        0
    };
    let owned_stall = if want & mode::GR_STALL != 0 {
        routing.gr_stall_mask()
    } else {
        0
    };
    e.owned_nonstall.store(owned_nonstall, Ordering::Release);
    e.owned_stall.store(owned_stall, Ordering::Release);
    e.nonstall.store(owned_nonstall, Ordering::Release);
    let ce = [0u32, 1, 2, 3].map(|i| io.rd(ns::CE_INTR_ENABLE + ns::CE_STRIDE * i));
    let en0 = io.rd(ns::PMC_INTR_EN_STALL);
    // SAFETY: `pci` is the live device pointer and every call only records a note
    // or reads one of this GPU's BAR0 registers.
    unsafe {
        nv_rs_bringup_note(pci, note::NONSTALL_MASK, owned_nonstall);
        nv_rs_bringup_note(pci, note::STALL_MASK, owned_stall);
        nv_rs_bringup_note(pci, note::EN_STALL_BEFORE, en0);
        nv_rs_bringup_note(pci, note::EN_NONSTALL_BEFORE, io.rd(ns::PMC_INTR_EN_NONSTALL));
        nv_rs_bringup_note(
            pci,
            note::SOURCE_ENABLES,
            ns::pack_source_enables(io.rd(ns::GR_NONSTALL_ENABLE), ce),
        );
    }
    if owned_nonstall | owned_stall == 0 {
        // SAFETY: `pci` is the live device pointer and the note only records it.
        unsafe { nv_rs_bringup_note(pci, note::START, 2) };
        release(e);
        return;
    }
    let mut irq = core::ptr::null_mut();
    let ctx = core::ptr::from_ref(e).cast_mut().cast::<c_void>();
    // SAFETY: `pci` is live, `e` is a claimed static slot for its lifetime, and the
    // callback table/context stay valid until `nv_rs_irq_close` in `stop`.
    let rc = unsafe { nv_rs_irq_prepare(pci, MSI, 1, &GP102_OPS, ctx, &mut irq) };
    if rc != 0 || irq.is_null() {
        let rc = if rc != 0 { rc } else { ENODEV };
        // SAFETY: `pci` is the live device pointer and the note only records it.
        unsafe { nv_rs_bringup_note(pci, note::START, errno_note(rc)) };
        release(e);
        return;
    }
    e.irq.store(irq, Ordering::Release);
    // SAFETY: `irq` is the non-null vector handle returned by `nv_rs_irq_prepare`.
    let rc = unsafe { nv_rs_irq_arm(irq) };
    if rc != 0 {
        // SAFETY: `irq` is the handle returned by `nv_rs_irq_prepare` and owns its vector.
        let closed = unsafe { nv_rs_irq_close(irq) };
        if closed == 0 {
            e.irq.store(core::ptr::null_mut(), Ordering::Release);
        }
        e.clear_owned(&mut io);
        // SAFETY: `pci` is the live device pointer and the note only records it.
        unsafe { nv_rs_bringup_note(pci, note::START, errno_note(rc)) };
        // The vector was live for a moment, so the deferred worker may be looking at the slot.
        // A failed close keeps the handle on the slot so a later `start`/`stop` retries it.
        e.close_pending.store(closed != 0, Ordering::Release);
        e.closed.store(closed == 0, Ordering::Release);
        return;
    }
    // SAFETY: `pci` is the live device pointer and the note only records it.
    unsafe { nv_rs_bringup_note(pci, note::START, 0) };
    ga10x_gsp::note(
        pci,
        b"gp102 events: on (GPU, non-stall mask, GR stall mask, PMC_INTR_EN(0) before)\0",
        u64::from(gpu),
        u64::from(owned_nonstall),
        u64::from(owned_stall),
        u64::from(en0),
    );
}

/// `abandoned` is set when the runtime stop gave the device up (frozen BAR0 after a PCIe error,
/// or lost): the interrupt is still closed and the slot released, but BAR0 is left alone.
/// Every path that makes `nv_rs_runtime_park_wait` return event 5 (`runtime_abandon`) has
/// `bar0_frozen` set or the device removed before the parked thread observes it, so a
/// concurrent `rearm_stall` enable that passed its state check is refused by
/// `nv_rs_pci_write32_irq` instead of reaching BAR0 after `lost` is published.
#[inline(never)]
pub(crate) fn stop(pci: *mut c_void, abandoned: bool) -> i32 {
    if pci.is_null() {
        return 0;
    }
    let Some(e) = find(pci) else {
        return 0;
    };
    if e.closed.load(Ordering::Acquire) {
        // Already closed when arming failed in `start`.
        return 0;
    }
    let mut closed = 0i32;
    let mut en_nonstall_after = 0u32;
    let mut en_stall_after = 0u32;
    // Serialize the stop/close-failure state transition with the deferred
    // worker's node lock, and take the leaf EventsLock for each entry-state
    // update so rearm/recheck cannot interleave with `on` restoration or a
    // retained-close reset.
    // SAFETY: `stop` runs under `nv_rs_rm_api_lock`; releasing it around the
    // node lock preserves lock ordering and keeps teardown deadlock-free.
    unsafe {
        crate::rmapi_node::with_rmapi_node_lock_from_api(&mut || {
            let was_on = {
                let _lock = EventsLock::acquire();
                e.lost.store(abandoned, Ordering::Release);
                e.on.swap(false, Ordering::SeqCst)
            };
            let irq = e.irq.load(Ordering::Acquire);
            closed = if irq.is_null() {
                0
            } else {
                // SAFETY: `irq` was published by `start`; a successful close frees the
                // vector exactly once, while a failed close keeps the handle for retry.
                nv_rs_irq_close(irq)
            };
            {
                let _lock = EventsLock::acquire();
                if closed == 0 {
                    e.irq.store(core::ptr::null_mut(), Ordering::Release);
                } else if was_on && !abandoned {
                    // A failed close retains the registration and may leave the stopped slot's
                    // rollback unmask in place. Restore `on` so top/unmask/retry match the
                    // retained interrupt until a later close retry succeeds.
                    e.on.store(true, Ordering::Release);
                }
                e.close_pending.store(closed != 0, Ordering::Release);
            }
            let mut io = Io::new(pci);
            if !abandoned {
                let _lock = EventsLock::acquire();
                e.clear_owned_for_storm(&mut io);
                en_nonstall_after = io.rd(ns::PMC_INTR_EN_NONSTALL);
                en_stall_after = io.rd(ns::PMC_INTR_EN_STALL);
            }
        });
    }
    let mut fl = e.flags.load(Ordering::Relaxed);
    if e.stall_parked.load(Ordering::Relaxed) {
        fl |= flags::STALL_PARKED;
    }
    // SAFETY: `pci` is the live device pointer and each call only records notes or
    // reads this GPU's BAR0 registers while `abandoned` is false.
    unsafe {
        nv_rs_bringup_note(pci, note::IRQS, sat(e.irqs.load(Ordering::Relaxed)));
        nv_rs_bringup_note(pci, note::POSTS, sat(e.posts.load(Ordering::Relaxed)));
        nv_rs_bringup_note(
            pci,
            note::SEEN,
            ns::pack_seen(e.seen.load(Ordering::Relaxed), e.registered.load(Ordering::Relaxed)),
        );
        nv_rs_bringup_note(
            pci,
            note::STALL_SERVICED,
            sat(e.stall_serviced.load(Ordering::Relaxed)),
        );
        nv_rs_bringup_note(pci, note::FLAGS, fl);
        nv_rs_bringup_note(pci, note::STUCK, e.stuck.load(Ordering::Relaxed));
        nv_rs_bringup_note(pci, note::FOREIGN, e.foreign.load(Ordering::Relaxed));
        if !abandoned {
            nv_rs_bringup_note(pci, note::EN_NONSTALL_AFTER, en_nonstall_after);
            nv_rs_bringup_note(pci, note::EN_STALL_AFTER, en_stall_after);
        }
    }
    ga10x_gsp::note(
        pci,
        b"gp102 events: off (close rc, interrupts, posts, GR stall services)\0",
        closed as u64,
        e.irqs.load(Ordering::Relaxed),
        e.posts.load(Ordering::Relaxed),
        e.stall_serviced.load(Ordering::Relaxed),
    );
    {
        let _lock = EventsLock::acquire();
        e.closed.store(closed == 0, Ordering::Release);
    }
    closed
}

/// Frees the slot of a GP102 whose events were stopped. The caller holds `nv_rs_rmapi_lock`,
/// the lock `retry` runs under, so the deferred worker is never reading a slot while it is
/// reset or after another GPU has claimed it. A slot whose interrupt could not be closed stays
/// claimed: its handler may still run.
pub(crate) fn release_stopped(pci: *mut c_void) {
    if let Some(e) = stopped(pci) {
        let _lock = EventsLock::acquire();
        release(e);
    }
}

fn stopped(pci: *mut c_void) -> Option<&'static Entry> {
    find(pci).filter(|e| e.closed.load(Ordering::Acquire))
}

/// Whether `release_stopped` has a slot to free for this GPU.
pub(crate) fn awaits_release(pci: *mut c_void) -> bool {
    stopped(pci).is_some()
}

/// Rate-limited recheck of a parked GR stall source, called from the runtime kthread wake loop
/// (`park_legacy_runtime`). In stall-only mode no unrelated interrupt wakes `gp102_thread`, so a
/// source parked after exhausted deferred retries would otherwise stay masked after clearing.
pub(crate) fn recheck_parked_stall(pci: *mut c_void) {
    if pci.is_null() {
        return;
    }
    if let Some(e) = find(pci) {
        e.recheck_parked_stall();
    }
}

/// Deferred retry called under `nv_rs_rmapi_lock` from `ga10x_events::retry`.
pub(crate) fn retry(post_now: &mut dyn FnMut(u32, u32)) {
    for cell in GP102.0.iter() {
        // SAFETY: the static table entries live for the program lifetime and are
        // only read as shared references; all fields are atomic.
        let e = unsafe { &*cell.get() };
        if e.pci().is_null() || !e.on.load(Ordering::Acquire) {
            continue;
        }
        let gpu = e.gpu.load(Ordering::Acquire);
        if e.stall_deferred.load(Ordering::Acquire) {
            let _in_flight = StallInFlightGuard::enter(&e.stall_in_flight);
            if e.stall_deferred.swap(false, Ordering::AcqRel)
                && !e.tripped.load(Ordering::Acquire)
                && !e.stall_off.load(Ordering::Acquire)
            {
                // SAFETY: `retry` runs under the RM API node lock as required by the callee.
                unsafe { crate::rmapi_node::service_gpu_interrupts(gpu) };
                e.stall_serviced.fetch_add(1, Ordering::Relaxed);
                e.settle_stall();
            }
        }
        let p = e.pending.swap(0, Ordering::AcqRel);
        if p != 0 {
            post_now(gpu, p);
            e.posts.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmapi_node::test_locks;

    unsafe extern "C" {
        fn fixture_gsp_regs(on: bool);
        fn fixture_gsp_regs_of(pci: *mut c_void);
        fn fixture_irq_write_fail(fail: bool);
        fn fixture_irq_regs(
            model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
        );
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_gp102_events_set(mask: u32);
        fn fixture_gp102_irq_mock(enable: bool, prepare_rc: i32, arm_rc: i32, close_rc: i32);
        fn fixture_gp102_irq_close_rc_set(close_rc: i32);
        fn fixture_gp102_irq_last_ctx() -> *mut c_void;
        safe fn nv_rs_test_pci_gpu_id_set(gpu_id: u32);
    }

    struct Gp102IrqFixture {
        pci: *mut c_void,
    }

    impl Gp102IrqFixture {
        fn new(mask: u32) -> Self {
            // SAFETY: Single-threaded host test fixture setup.
            let pci = unsafe {
                let pci = fixture_pci_create();
                assert!(!pci.is_null());
                fixture_gsp_regs(true);
                fixture_gsp_regs_of(pci);
                fixture_gp102_events_set(mask);
                fixture_gp102_irq_mock(true, 0, 0, 0);
                nv_rs_test_pci_gpu_id_set(31);
                pci
            };
            // A PTOP table with GR0 at interrupt bit 12 and LCE0..2 at 22, 5 and 6,
            // matching the GP102 routing used by the runtime.
            const CHAIN: u32 = 0x8000_0000;
            let engine_type = |kind: u32| (kind << 2) | 3 | CHAIN;
            let data = |inst: u32| (inst << 26) | 1 | CHAIN;
            let enum_intr = |intr: u32| (intr << 15) | 8 | 2;
            let mut io = Io::new(pci);
            io.wr(ns::PTOP_DEVICE_INFO, engine_type(0x00));
            io.wr(ns::PTOP_DEVICE_INFO + 4, data(0));
            io.wr(ns::PTOP_DEVICE_INFO + 8, enum_intr(12));
            for (i, intr) in [22u32, 5, 6].into_iter().enumerate() {
                let base = ns::PTOP_DEVICE_INFO + 12 * (i as u32 + 1);
                io.wr(base, engine_type(0x13));
                io.wr(base + 4, data(i as u32));
                io.wr(base + 8, enum_intr(intr));
            }
            io.wr(ns::PTOP_DEVICE_INFO + 48, 0);
            Self { pci }
        }
    }

    impl Drop for Gp102IrqFixture {
        fn drop(&mut self) {
            // SAFETY: Restores all global host fixture state even if a test panics.
            unsafe {
                fixture_gp102_irq_close_rc_set(0);
                let _ = stop(self.pci, false);
                release_stopped(self.pci);
                fixture_gp102_irq_mock(false, 0, 0, 0);
                fixture_gp102_events_set(0);
                fixture_gsp_regs(false);
                let _ = fixture_pci_close(self.pci);
            }
        }
    }

    #[test]
    fn mask_reports_a_refused_enable_clear_and_retries_it() {
        let cell = EMPTY;
        // SAFETY: `cell` is a test-local `UnsafeCell`, only shared references to the
        // all-atomic `Entry` are taken, and the C fixture records IRQ writes in its
        // own test-only table with a null pci token.
        unsafe {
            let e = &*cell.get();
            e.owned_nonstall.store(1 << 12, Ordering::Release);
            e.owned_stall.store(0, Ordering::Release);
            let ctx = core::ptr::from_ref(e).cast_mut().cast::<c_void>();
            fixture_gsp_regs(true);
            fixture_irq_write_fail(true);
            assert_eq!(gp102_mask(ctx), ENODEV);
            fixture_irq_write_fail(false);
            assert_eq!(gp102_mask(ctx), 0);
            let mut word = 0u32;
            assert_eq!(
                nv_rs_pci_read32_irq(
                    core::ptr::null_mut(),
                    u64::from(ns::PMC_INTR_EN_CLEAR_NONSTALL),
                    &mut word,
                ),
                0
            );
            assert_eq!(word, 1 << 12);
            fixture_gsp_regs(false);
        }
    }

    #[test]
    fn storm_clear_obligation_stays_pending_until_the_mask_write_succeeds() {
        let cell = EMPTY;
        // SAFETY: `cell` is a test-local `UnsafeCell`, only shared references to the
        // all-atomic `Entry` are taken, and the C fixture records IRQ writes in its
        // own test-only table with a null pci token.
        unsafe {
            let e = &*cell.get();
            e.owned_nonstall.store(1 << 12, Ordering::Release);
            e.owned_stall.store(0, Ordering::Release);
            let mut io = Io::new(core::ptr::null_mut());
            fixture_gsp_regs(true);
            fixture_irq_write_fail(true);
            e.clear_owned_for_storm(&mut io);
            assert!(e.storm_clear_pending.load(Ordering::Acquire));

            fixture_irq_write_fail(false);
            let mut io = Io::new(core::ptr::null_mut());
            e.clear_owned_for_storm(&mut io);
            assert!(!e.storm_clear_pending.load(Ordering::Acquire));
            fixture_gsp_regs(false);
        }
    }

    #[test]
    fn failed_rearm_preserves_the_stall_retry_count_until_the_enable_succeeds() {
        let cell = EMPTY;
        // SAFETY: `cell` is a test-local `UnsafeCell`, only shared references to the
        // all-atomic `Entry` are taken, and the C fixture records IRQ writes in its
        // own test-only table with a null pci token.
        unsafe {
            let e = &*cell.get();
            e.on.store(true, Ordering::Release);
            e.owned_nonstall.store(0, Ordering::Release);
            e.owned_stall.store(1 << 2, Ordering::Release);
            e.stall_parked.store(true, Ordering::Release);
            e.stall_requeues
                .store(ns::MAX_STALL_RETRIES, Ordering::Release);
            fixture_gsp_regs(true);
            fixture_irq_write_fail(true);
            assert!(
                !e.rearm_stall(),
                "a refused stall-enable write must not report success"
            );
            assert!(e.stall_parked.load(Ordering::Acquire));
            assert_eq!(
                e.stall_requeues.load(Ordering::Acquire),
                ns::MAX_STALL_RETRIES,
                "a failed rearm must preserve the exhausted retry count"
            );

            e.settle_stall();
            assert_ne!(
                e.flags.load(Ordering::Relaxed) & flags::STALL_PARKED,
                0,
                "an exhausted retry count must keep the stall parked"
            );
            assert_eq!(
                e.stall_requeues.load(Ordering::Acquire),
                ns::MAX_STALL_RETRIES
            );

            fixture_irq_write_fail(false);
            assert!(e.rearm_stall(), "the next successful enable re-arms the stall");
            assert!(!e.stall_parked.load(Ordering::Acquire));
            assert_eq!(
                e.stall_requeues.load(Ordering::Acquire),
                0,
                "retry count resets only after the enable write succeeds"
            );

            // The periodic parked-stall recheck uses the same reset rule.
            e.stall_parked.store(true, Ordering::Release);
            e.stall_requeues
                .store(ns::MAX_STALL_RETRIES, Ordering::Release);
            e.stall_recheck_ns.store(0, Ordering::Relaxed);
            e.recheck_parked_stall();
            assert!(!e.stall_parked.load(Ordering::Acquire));
            assert_eq!(e.stall_requeues.load(Ordering::Acquire), 0);
            fixture_gsp_regs(false);
        }
    }

    static FRESH_STALL_PENDING: AtomicBool = AtomicBool::new(false);
    static FRESH_STALL_ARMED: AtomicBool = AtomicBool::new(false);
    static FRESH_STALL_ENABLED: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn fresh_stall_regs(
        _pci: *mut c_void,
        offset: u64,
        value: *mut u32,
        write: bool,
    ) -> i32 {
        let owned = 1u32 << 2;
        if !write {
            let word = match offset {
                x if x == u64::from(ns::PMC_INTR_STALL) => {
                    if FRESH_STALL_PENDING.load(Ordering::Acquire) {
                        owned
                    } else {
                        0
                    }
                }
                x if x == u64::from(ns::PMC_INTR_EN_STALL) => {
                    if FRESH_STALL_ENABLED.load(Ordering::Acquire) {
                        owned
                    } else {
                        0
                    }
                }
                _ => 0,
            };
            // SAFETY: the C ABI caller passes a valid `u32` out-pointer for reads.
            unsafe { *value = word };
            return 0;
        }
        match offset {
            x if x == u64::from(ns::PMC_INTR_EN_SET_STALL) => {
                FRESH_STALL_ENABLED.store(true, Ordering::Release);
                if FRESH_STALL_ARMED.swap(false, Ordering::AcqRel) {
                    FRESH_STALL_PENDING.store(true, Ordering::Release);
                }
            }
            x if x == u64::from(ns::PMC_INTR_EN_CLEAR_STALL) => {
                FRESH_STALL_ENABLED.store(false, Ordering::Release);
            }
            _ => {}
        }
        0
    }

    #[test]
    fn fresh_stall_during_rearm_keeps_the_entry_parked_until_the_bit_clears() {
        struct IrqRegsGuard;
        impl Drop for IrqRegsGuard {
            fn drop(&mut self) {
                // SAFETY: restores the process-wide fixture model after this test.
                unsafe { fixture_irq_regs(None) };
            }
        }
        let _guard = IrqRegsGuard;
        FRESH_STALL_PENDING.store(false, Ordering::Release);
        FRESH_STALL_ARMED.store(true, Ordering::Release);
        FRESH_STALL_ENABLED.store(false, Ordering::Release);
        // SAFETY: installs the test-local register model; the guard restores it on exit.
        unsafe { fixture_irq_regs(Some(fresh_stall_regs)) };
        let cell = EMPTY;
        // SAFETY: `cell` is a test-local `UnsafeCell`, only shared references to the
        // all-atomic `Entry` are taken, and the C fixture records IRQ writes in its
        // own test-only table with a null pci token.
        unsafe {
            let e = &*cell.get();
            e.on.store(true, Ordering::Release);
            e.owned_nonstall.store(0, Ordering::Release);
            e.owned_stall.store(1 << 2, Ordering::Release);
            e.stall_parked.store(true, Ordering::Release);
            e.stall_recheck_ns.store(0, Ordering::Relaxed);
            assert!(
                !e.rearm_stall(),
                "a GR stall arriving before the enable write must not report success"
            );
            assert!(
                e.stall_parked.load(Ordering::Acquire),
                "the entry keeps its parked state until the fresh stall clears"
            );
            assert!(
                !FRESH_STALL_ENABLED.load(Ordering::Acquire),
                "the owned GR stall enable is cleared after the fresh stall"
            );
            assert!(
                FRESH_STALL_PENDING.load(Ordering::Acquire),
                "the fresh GR stall bit itself stays pending"
            );
            assert_eq!(e.stall_requeues.load(Ordering::Acquire), 0);

            FRESH_STALL_PENDING.store(false, Ordering::Release);
            e.recheck_parked_stall();
            assert!(
                !e.stall_parked.load(Ordering::Acquire),
                "the parked recheck re-arms once the stall bit clears"
            );
            assert!(FRESH_STALL_ENABLED.load(Ordering::Acquire));
        }
    }

    #[test]
    fn parked_stall_recheck_skips_while_a_stall_service_is_in_flight() {
        let cell = EMPTY;
        // SAFETY: `cell` is a test-local `UnsafeCell`, only shared references to the
        // all-atomic `Entry` are taken, and the C fixture records IRQ writes in its
        // own test-only table with a null pci token.
        unsafe {
            let e = &*cell.get();
            e.on.store(true, Ordering::Release);
            e.owned_nonstall.store(0, Ordering::Release);
            e.owned_stall.store(1 << 2, Ordering::Release);
            e.stall_parked.store(true, Ordering::Release);
            e.stall_in_flight.store(true, Ordering::Release);
            e.stall_recheck_ns.store(0, Ordering::Relaxed);
            fixture_gsp_regs(true);

            e.recheck_parked_stall();
            assert!(
                e.stall_parked.load(Ordering::Acquire),
                "an in-flight stall service keeps the GR stall bit masked"
            );
            assert_eq!(
                e.stall_recheck_ns.load(Ordering::Relaxed),
                0,
                "a skipped recheck must not consume the rate-limit interval"
            );

            e.stall_in_flight.store(false, Ordering::Release);
            e.recheck_parked_stall();
            assert!(
                !e.stall_parked.load(Ordering::Acquire),
                "the parked stall re-arms once no service is in flight"
            );
            assert_ne!(e.stall_recheck_ns.load(Ordering::Relaxed), 0);
            fixture_gsp_regs(false);
        }
    }

    #[test]
    fn irq_thread_keeps_stall_parked_while_deferred_service_is_active() {
        let cell = EMPTY;
        // SAFETY: `cell` is a test-local `UnsafeCell`, only shared references to the
        // all-atomic `Entry` are taken, and the C fixture records IRQ writes in its
        // own test-only table with a null pci token.
        unsafe {
            let e = &*cell.get();
            e.on.store(true, Ordering::Release);
            e.owned_nonstall.store(0, Ordering::Release);
            e.owned_stall.store(1 << 2, Ordering::Release);
            e.stall_parked.store(true, Ordering::Release);
            e.stall_deferred.store(true, Ordering::Release);
            fixture_gsp_regs(true);
            let ctx = core::ptr::from_ref(e).cast_mut().cast::<c_void>();

            gp102_thread(ctx, 0);
            assert!(
                e.stall_parked.load(Ordering::Acquire),
                "queued deferred service keeps the GR stall masked"
            );
            assert_ne!(
                e.flags.load(Ordering::Relaxed) & flags::STALL_PARKED,
                0
            );

            e.stall_deferred.store(false, Ordering::Release);
            e.stall_in_flight.store(true, Ordering::Release);
            e.flags.store(0, Ordering::Relaxed);
            gp102_thread(ctx, 0);
            assert!(
                e.stall_parked.load(Ordering::Acquire),
                "in-flight deferred service keeps the GR stall masked"
            );
            assert_ne!(
                e.flags.load(Ordering::Relaxed) & flags::STALL_PARKED,
                0
            );

            // Once the deferred service owner completes, its rearm is preserved.
            e.stall_in_flight.store(false, Ordering::Release);
            gp102_thread(ctx, 0);
            assert!(
                !e.stall_parked.load(Ordering::Acquire),
                "the IRQ thread re-arms after the deferred service completes"
            );
            fixture_gsp_regs(false);
        }
    }

    static STALL_TRIP_TARGET: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
    static STALL_UNLOCKED: AtomicBool = AtomicBool::new(false);

    fn trip_after_trylock() {
        // SAFETY: the test points this at its live test-local `Entry` before arming the hook.
        let e = unsafe { &*STALL_TRIP_TARGET.load(Ordering::Acquire).cast::<Entry>() };
        e.tripped.store(true, Ordering::Release);
    }

    fn mark_stall_unlocked() {
        STALL_UNLOCKED.store(true, Ordering::Release);
    }

    fn unexpected_trylock() {
        panic!("the node lock is not tried after the storm guard tripped");
    }

    #[test]
    fn service_stall_releases_the_lock_without_servicing_when_the_storm_guard_trips() {
        let cell = EMPTY;
        // SAFETY: `cell` is a test-local `UnsafeCell`, only shared references to the
        // all-atomic `Entry` are taken, and the lock hooks are thread-local test stubs.
        unsafe {
            let e = &*cell.get();
            e.on.store(true, Ordering::Release);
            e.owned_nonstall.store(0, Ordering::Release);
            e.owned_stall.store(0, Ordering::Release);
            STALL_TRIP_TARGET.store(
                core::ptr::from_ref(e).cast_mut().cast::<c_void>(),
                Ordering::Release,
            );
            STALL_UNLOCKED.store(false, Ordering::Release);
            // One busy attempt makes the IRQ thread wait before the lock is acquired;
            // the hook then trips the storm guard immediately after acquisition.
            test_locks::TRYLOCK_BUSY.set(false);
            test_locks::TRYLOCK_BUSY_COUNT.set(1);
            test_locks::AFTER_TRYLOCK.set(Some(trip_after_trylock));
            test_locks::AFTER_UNLOCK.set(Some(mark_stall_unlocked));
            e.service_stall();
            test_locks::AFTER_TRYLOCK.set(None);
            test_locks::AFTER_UNLOCK.set(None);
            test_locks::TRYLOCK_BUSY_COUNT.set(0);
            STALL_TRIP_TARGET.store(core::ptr::null_mut(), Ordering::Release);

            assert!(e.tripped.load(Ordering::Acquire));
            assert!(
                STALL_UNLOCKED.load(Ordering::Acquire),
                "the acquired RM API node lock is released"
            );
            assert_eq!(
                e.stall_serviced.load(Ordering::Relaxed),
                0,
                "the storm trip must stop the service before service_gpu_interrupts"
            );
        }
    }

    #[test]
    fn service_stall_does_not_trylock_after_the_storm_guard_tripped() {
        let cell = EMPTY;
        // SAFETY: `cell` is a test-local `UnsafeCell`, only shared references to the
        // all-atomic `Entry` are taken, and the lock hooks are thread-local test stubs.
        unsafe {
            let e = &*cell.get();
            e.on.store(true, Ordering::Release);
            e.tripped.store(true, Ordering::Release);
            STALL_UNLOCKED.store(false, Ordering::Release);
            test_locks::TRYLOCK_BUSY.set(false);
            test_locks::TRYLOCK_BUSY_COUNT.set(0);
            test_locks::AFTER_TRYLOCK.set(Some(unexpected_trylock));
            test_locks::AFTER_UNLOCK.set(Some(mark_stall_unlocked));
            e.service_stall();
            test_locks::AFTER_TRYLOCK.set(None);
            test_locks::AFTER_UNLOCK.set(None);

            assert!(!STALL_UNLOCKED.load(Ordering::Acquire));
            assert_eq!(e.stall_serviced.load(Ordering::Relaxed), 0);
        }
    }

    static STALL_IN_FLIGHT_TARGET: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
    static STALL_IN_FLIGHT_AT_UNLOCK: AtomicBool = AtomicBool::new(false);

    fn observe_in_flight_at_unlock() {
        // SAFETY: the test points this at its live test-local `Entry` before arming the hook.
        let e = unsafe { &*STALL_IN_FLIGHT_TARGET.load(Ordering::Acquire).cast::<Entry>() };
        STALL_IN_FLIGHT_AT_UNLOCK.store(
            e.stall_in_flight.load(Ordering::Acquire),
            Ordering::Release,
        );
    }

    #[test]
    fn stall_in_flight_stays_set_until_the_service_pass_returns() {
        let cell = EMPTY;
        // SAFETY: `cell` is a test-local `UnsafeCell`, only shared references to the
        // all-atomic `Entry` are taken, and the lock hooks are thread-local test stubs.
        unsafe {
            let e = &*cell.get();
            e.on.store(true, Ordering::Release);
            e.owned_nonstall.store(0, Ordering::Release);
            e.owned_stall.store(1 << 2, Ordering::Release);
            STALL_IN_FLIGHT_TARGET.store(
                core::ptr::from_ref(e).cast_mut().cast::<c_void>(),
                Ordering::Release,
            );
            STALL_IN_FLIGHT_AT_UNLOCK.store(false, Ordering::Release);
            fixture_gsp_regs(true);
            test_locks::TRYLOCK_BUSY.set(false);
            test_locks::TRYLOCK_BUSY_COUNT.set(0);
            test_locks::AFTER_TRYLOCK.set(None);
            test_locks::AFTER_UNLOCK.set(Some(observe_in_flight_at_unlock));
            e.service_stall();
            test_locks::AFTER_UNLOCK.set(None);
            STALL_IN_FLIGHT_TARGET.store(core::ptr::null_mut(), Ordering::Release);

            assert!(
                STALL_IN_FLIGHT_AT_UNLOCK.load(Ordering::Acquire),
                "the in-flight marker is still set when service_gpu_interrupts completes"
            );
            assert!(
                !e.stall_in_flight.load(Ordering::Acquire),
                "the in-flight marker clears once the service pass returns"
            );
            assert_eq!(e.stall_serviced.load(Ordering::Relaxed), 1);
            fixture_gsp_regs(false);
        }
    }

    #[test]
    fn deferred_stall_service_holds_in_flight_until_interrupt_service_returns() {
        let source = include_str!("gp102_events.rs");
        let service_stall = source
            .split_once("fn service_stall(&self) {")
            .expect("service_stall")
            .1;
        let service_stall = &service_stall[..service_stall.find("\n    /// After a service pass").expect("settle")];
        let ingress = service_stall
            .find("StallInFlightGuard::enter(&self.stall_in_flight)")
            .expect("threaded in-flight guard");
        let service = service_stall
            .find("service_gpu_interrupts(gpu)")
            .expect("threaded service call");
        assert!(
            ingress < service,
            "the threaded stall service enters in-flight before calling service_gpu_interrupts"
        );

        let retry = source
            .split_once("pub(crate) fn retry(")
            .expect("retry")
            .1;
        let retry = &retry[..retry.find("\n#[cfg(test)]").expect("tests")];
        let guard = retry
            .find("StallInFlightGuard::enter(&e.stall_in_flight)")
            .expect("deferred in-flight guard");
        let service = retry
            .find("service_gpu_interrupts(gpu)")
            .expect("deferred service call");
        let settle = retry
            .find("e.settle_stall();")
            .expect("deferred settle");
        assert!(
            guard < service && service < settle,
            "the deferred stall service holds its in-flight guard across service_gpu_interrupts"
        );

        let recheck = source
            .split_once("fn recheck_parked_stall(&self) {")
            .expect("recheck")
            .1;
        let recheck = &recheck[..recheck.find("\n    fn post(&self)").expect("post")];
        assert!(
            recheck.contains(
                "deferred: self.stall_deferred.load(Ordering::Acquire)\n                    || self.stall_in_flight.load(Ordering::Acquire),"
            ),
            "parked-stall recheck treats an in-flight stall service as deferred"
        );

        let thread = source
            .split_once("unsafe extern \"C\" fn gp102_thread(")
            .expect("thread")
            .1;
        let thread = &thread[..thread.find("\nstatic GP102_OPS").expect("ops")];
        let deferred = thread
            .find(
                "let deferred_service = e.stall_deferred.load(Ordering::Acquire)\n            || e.stall_in_flight.load(Ordering::Acquire);",
            )
            .expect("IRQ-thread deferred service gate");
        let rearm = thread.find("e.rearm_stall()").expect("IRQ-thread rearm");
        assert!(
            deferred < rearm,
            "the IRQ thread keeps the GR stall parked while a deferred service is active"
        );
    }

    #[test]
    fn top_fast_posts_nonstall_slots_and_queues_only_the_remainder() {
        let source = include_str!("gp102_events.rs");
        let top = source
            .find("unsafe extern \"C\" fn gp102_top(")
            .expect("gp102_top");
        let top = &source[top..];
        let top = &top[..top.find("\nunsafe extern \"C\" fn gp102_thread(").expect("thread")];
        let fast = top
            .find("crate::ga10x_events::fast_post_nonstall(e.gpu.load(Ordering::Acquire), t.slots)")
            .expect("fast post call");
        let queue = top.find("e.pending.fetch_or(rem, Ordering::AcqRel)").expect("remainder queue");
        assert!(fast < queue, "fast post runs before queueing IRQ-thread work");
        assert!(top.contains("if rem != 0 {"));
        assert!(!top.contains("e.pending.fetch_or(t.slots"));
    }

    #[test]
    fn close_failure_keeps_the_irq_handle_for_retry() {
        let source = include_str!("gp102_events.rs");
        let start = source
            .split_once("pub(crate) fn start(")
            .expect("start")
            .1;
        let start = &start[..start.find("\n/// `abandoned`").expect("stop")];
        assert!(
            start.contains(
                "if closed == 0 {\n            e.irq.store(core::ptr::null_mut(), Ordering::Release);\n        }"
            ),
            "an arming failure that cannot close the vector keeps its handle"
        );
        let stop = source.split_once("pub(crate) fn stop(").expect("stop").1;
        let stop = &stop[..stop.find("\n/// Frees the slot").expect("next")];
        assert!(
            stop.contains(
                "if closed == 0 {\n                    e.irq.store(core::ptr::null_mut(), Ordering::Release);\n                }"
            ),
            "a failed close leaves the handle on the slot for a later retry"
        );
        assert!(
            stop.contains("e.close_pending.store(closed != 0, Ordering::Release);")
                && stop.contains("e.closed.store(closed == 0, Ordering::Release);")
                && stop.trim_end().ends_with("closed\n}"),
            "stop returns the close failure and marks the retained handle for retry"
        );
        assert!(
            stop.contains("e.on.swap(false, Ordering::SeqCst)")
                && stop.contains(
                    "} else if was_on && !abandoned {\n                    // A failed close retains the registration and may leave the stopped slot's\n                    // rollback unmask in place. Restore `on` so top/unmask/retry match the\n                    // retained interrupt until a later close retry succeeds.\n                    e.on.store(true, Ordering::Release);\n                }"
                ),
            "a failed stop close restores `on` for the retained rollback-unmasked slot"
        );
        assert!(
            start.contains(
                "if closed != 0 {\n                        let _lock = EventsLock::acquire();\n                        if was_on {\n                            // A failed close retains the registration and its rollback unmask in\n                            // place; restore the retained slot's active state so top/unmask/retry\n                            // agree with the still-armed interrupt.\n                            e.on.store(true, Ordering::Release);\n                        }"
            ),
            "a failed retry close in start restores `on` for the retained slot"
        );
        assert!(
            start.contains("if !e.close_pending.load(Ordering::Acquire)")
                && start.contains("e.close_pending.store(false, Ordering::Release);\n                release(e);"),
            "the next start retries a retained close before claiming a slot"
        );
        assert!(
            start.contains("with_rmapi_node_lock_from_api(&mut || {")
                && stop.contains("with_rmapi_node_lock_from_api(&mut || {")
                && start.contains("let _lock = EventsLock::acquire();\n                e.close_pending.store(false, Ordering::Release);\n                release(e);"),
            "the retained-close reset is serialized with retry (node lock) and rearm (EventsLock)"
        );
        let release = source
            .split_once("pub(crate) fn release_stopped(")
            .expect("release_stopped")
            .1;
        assert!(
            release.contains("let _lock = EventsLock::acquire();\n        release(e);"),
            "release_stopped serializes the slot reset with rearm/recheck"
        );
        assert!(
            source.contains("fn rearm_stall(&self) -> bool {\n        let _lock = EventsLock::acquire();")
                && source.contains("fn recheck_parked_stall(&self) {\n        let _lock = EventsLock::acquire();"),
            "rearm and parked-stall recheck serialize against slot reset"
        );
    }

    #[test]
    fn failed_stop_close_restores_on_for_the_retained_slot() {
        let fixture = Gp102IrqFixture::new(mode::NONSTALL | mode::GR_STALL);
        // SAFETY: Single-threaded host test fixture configuration.
        unsafe {
            fixture_gp102_irq_mock(true, 0, 0, -5);
            start(fixture.pci);
            let ctx = fixture_gp102_irq_last_ctx();
            assert!(!ctx.is_null());
            // SAFETY: `ctx` is the live fixture Entry pointer.
            let e = &*ctx.cast::<Entry>();
            assert!(e.on.load(Ordering::Acquire), "start unmasks the event slot");

            assert_eq!(stop(fixture.pci, false), -5);
            assert!(
                e.on.load(Ordering::Acquire),
                "a failed close restores `on` for the retained slot"
            );
            assert!(!e.closed.load(Ordering::Acquire));
            assert!(e.close_pending.load(Ordering::Acquire));
            assert_ne!(e.irq.load(Ordering::Acquire), core::ptr::null_mut());
        }
    }

    #[test]
    fn start_retries_a_retained_close_and_resets_the_slot_for_rearm() {
        let fixture = Gp102IrqFixture::new(mode::NONSTALL | mode::GR_STALL);
        // SAFETY: Single-threaded host test fixture configuration.
        unsafe {
            fixture_gp102_irq_mock(true, 0, 0, -5);
            start(fixture.pci);
            let ctx = fixture_gp102_irq_last_ctx();
            assert!(!ctx.is_null());
            // SAFETY: `ctx` is the live fixture Entry pointer.
            let e = &*ctx.cast::<Entry>();
            assert_eq!(stop(fixture.pci, false), -5);
            assert!(e.close_pending.load(Ordering::Acquire));

            // The next start retries the retained close, resets the slot and
            // rearms events on a fresh vector.
            fixture_gp102_irq_close_rc_set(0);
            start(fixture.pci);
            let new_ctx = fixture_gp102_irq_last_ctx();
            assert!(!new_ctx.is_null());
            assert!(!e.close_pending.load(Ordering::Acquire));
            assert!(!e.closed.load(Ordering::Acquire));
            assert_ne!(e.irq.load(Ordering::Acquire), core::ptr::null_mut());
            assert!(e.on.load(Ordering::Acquire), "rearmed after retained-close reset");
            assert_eq!(stop(fixture.pci, false), 0);
        }
    }
}
