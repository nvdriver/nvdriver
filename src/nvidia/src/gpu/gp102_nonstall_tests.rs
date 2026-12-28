extern crate std;

use super::*;
use std::collections::HashMap;
use std::vec::Vec;

const CHAIN: u32 = 0x8000_0000;

fn engine_type(kind: u32) -> u32 {
    kind << 2 | 3 | CHAIN
}
fn data(inst: u32) -> u32 {
    inst << 26 | 1 | CHAIN
}
fn enum_intr(intr: u32) -> u32 {
    intr << 15 | 8 | 2
}

/// Synthetic GP102-like table: GR on bit 12, LCE0..4 on bits 5, 6, 7, 10, 11.
fn ptop() -> Vec<u32> {
    let mut t = std::vec![engine_type(0), data(0), enum_intr(12)];
    for (inst, intr) in [(0, 5), (1, 6), (2, 7), (3, 10), (4, 11)] {
        t.extend([engine_type(0x13), data(inst), enum_intr(intr)]);
    }
    t.extend([engine_type(0x0e), data(0), 2]);
    t.resize(64, 0);
    t
}

#[derive(Default)]
struct Mock {
    regs: HashMap<u32, u32>,
    reads: Vec<u32>,
    writes: Vec<(u32, u32)>,
}

impl Mock {
    fn set(&mut self, a: u32, v: u32) {
        self.regs.insert(a, v);
    }
    fn wrote(&self, a: u32) -> Vec<u32> {
        self.writes
            .iter()
            .filter(|w| w.0 == a)
            .map(|w| w.1)
            .collect()
    }
}

impl Bar0 for Mock {
    fn rd(&mut self, a: u32) -> u32 {
        self.reads.push(a);
        *self.regs.get(&a).unwrap_or(&0)
    }
    fn wr(&mut self, a: u32, v: u32) {
        self.writes.push((a, v));
        if a == GR_NONSTALL_STATUS || (CE_INTR_STATUS..CE_INTR_STATUS + 9 * CE_STRIDE).contains(&a)
        {
            let cur = self.rd(a);
            self.regs.insert(a, cur & !v);
        } else if a == PMC_INTR_EN_SET_STALL {
            let cur = self.rd(PMC_INTR_EN_STALL);
            self.regs.insert(PMC_INTR_EN_STALL, cur | v);
        } else if a == PMC_INTR_EN_CLEAR_STALL {
            let cur = self.rd(PMC_INTR_EN_STALL);
            self.regs.insert(PMC_INTR_EN_STALL, cur & !v);
        } else if a == PMC_INTR_EN_SET_NONSTALL {
            let cur = self.rd(PMC_INTR_EN_NONSTALL);
            self.regs.insert(PMC_INTR_EN_NONSTALL, cur | v);
        } else if a == PMC_INTR_EN_CLEAR_NONSTALL {
            let cur = self.rd(PMC_INTR_EN_NONSTALL);
            self.regs.insert(PMC_INTR_EN_NONSTALL, cur & !v);
        }
    }
}

struct RacingBar0<F> {
    mock: Mock,
    before_set_stall: Option<F>,
}

impl<F: FnOnce(&mut Mock)> Bar0 for RacingBar0<F> {
    fn rd(&mut self, a: u32) -> u32 {
        self.mock.rd(a)
    }
    fn wr(&mut self, a: u32, v: u32) {
        if a == PMC_INTR_EN_SET_STALL {
            if let Some(f) = self.before_set_stall.take() {
                f(&mut self.mock);
            }
        }
        self.mock.wr(a, v);
    }
}

struct ClearFailBar0<'a> {
    mock: Mock,
    state: &'a core::cell::Cell<RearmState>,
    failed: bool,
}

impl Bar0 for ClearFailBar0<'_> {
    fn rd(&mut self, a: u32) -> u32 {
        if self.failed {
            u32::MAX
        } else {
            self.mock.rd(a)
        }
    }
    fn wr(&mut self, a: u32, v: u32) {
        if a == PMC_INTR_EN_SET_STALL {
            let mut state = self.state.get();
            state.tripped = true;
            self.state.set(state);
            self.mock.wr(a, v);
            return;
        }
        if a == PMC_INTR_EN_CLEAR_NONSTALL || a == PMC_INTR_EN_CLEAR_STALL {
            self.failed = true;
            return;
        }
        self.mock.wr(a, v);
    }
    fn failed(&self) -> bool {
        self.failed
    }
}

fn routing() -> Routing {
    let t = ptop();
    Routing::from_ptop(|i| t[i as usize], GP102_CE_PRESENT).unwrap()
}

#[test]
fn ptop_decodes_gr_and_gp102_present_lces_only() {
    let r = routing();
    assert_eq!(r.gr_bit, 12);
    assert_eq!(&r.ce_bit[..5], &[5, 6, 7, 10, u32::MAX]);
    assert!(r.ce_bit[4..].iter().all(|&b| b == u32::MAX));
    assert_eq!(
        r.nonstall_mask(),
        1 << 12 | 1 << 5 | 1 << 6 | 1 << 7 | 1 << 10
    );
    assert_eq!(r.gr_stall_mask(), 1 << 12);
}

#[test]
fn ptop_enum_without_bit3_clears_intr_from_earlier_enum_in_chain() {
    // Example table: a GR descriptor chain whose second ENUM word has bit 3 clear
    // after a first ENUM word that named interrupt bit 12. The clear ENUM ends the
    // chain and must clear the earlier interrupt bit rather than reuse it; the next
    // chain (LCE0) still decodes its own ENUM bit 5.
    let mut t = std::vec![
        engine_type(0),
        data(0),
        enum_intr(12) | CHAIN,
        2,
        engine_type(0x13),
        data(0),
        enum_intr(5),
    ];
    t.resize(64, 0);
    let r = Routing::from_ptop(|i| t[i as usize], GP102_CE_PRESENT).unwrap();
    assert_eq!(r.gr_bit, u32::MAX);
    assert_eq!(r.ce_bit[0], 5);
    assert!(r.ce_bit[1..].iter().all(|&b| b == u32::MAX));
    assert_eq!(r.nonstall_mask(), 1 << 5);
}

#[test]
fn ptop_all_ones_or_empty_decodes_nothing() {
    let r = Routing::from_ptop(|_| u32::MAX, GP102_CE_PRESENT).unwrap();
    assert_eq!(r, Routing::NONE);
    assert_eq!(r.nonstall_mask(), 0);
    assert_eq!(r.gr_stall_mask(), 0);
    let r = Routing::from_ptop(|_| 0, GP102_CE_PRESENT).unwrap();
    assert_eq!(r, Routing::NONE);
}

#[test]
fn top_clears_gr_and_ce_sources_and_reports_slots() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12 | 1 << 10);
    m.set(GR_NONSTALL_STATUS, 2);
    m.set(CE_INTR_STATUS + 3 * CE_STRIDE, 2 | 1);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert!(t.claimed);
    assert_eq!(t.slots, 1 << SLOT_GR0 | 1 << slot_of_lce(3));
    assert_eq!(t.stuck, 0);
    assert_eq!(m.wrote(GR_NONSTALL_STATUS), [2]);
    assert_eq!(m.wrote(CE_INTR_STATUS + 3 * CE_STRIDE), [2]);
    assert_eq!(m.rd(CE_INTR_STATUS + 3 * CE_STRIDE), 1);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
    assert!(m.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
    assert!(m.wrote(MSI_REARM).is_empty());
}

#[test]
fn top_shared_gr_and_ce_bit_is_not_marked_stuck_when_one_clears() {
    let mut r = Routing::NONE;
    r.gr_bit = 12;
    r.ce_bit[0] = 12;
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12);
    m.set(GR_NONSTALL_STATUS, 2);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert!(t.claimed);
    assert_eq!(t.slots, 1 << SLOT_GR0);
    assert_eq!(t.stuck, 0);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
}

#[test]
fn top_masks_a_bit_whose_source_shows_nothing() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 7);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert!(t.claimed);
    assert_eq!(t.slots, 0);
    assert_eq!(t.stuck, 1 << 7);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL), [1 << 7]);
}

#[test]
fn top_ignores_bits_outside_the_mask_and_unclaimed_interrupts() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 11 | 1 << 12);
    m.set(GR_NONSTALL_STATUS, 2);
    let t = top(&mut m, &r, 1 << 5 | 1 << 6 | 1 << 7 | 1 << 10, 0);
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn top_masks_our_stall_bit_for_the_thread_and_foreign_ones_for_good() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12 | 1 << 8 | 1 << 24);
    m.set(PMC_INTR_EN_STALL, 1 << 12 | 1 << 8);
    let t = top(&mut m, &r, r.nonstall_mask(), r.gr_stall_mask());
    assert!(t.claimed && t.stall);
    assert_eq!(t.foreign, 1 << 8);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_STALL), [1 << 12, 1 << 8]);
}

#[test]
fn top_stall_bit_is_seen_even_when_the_enable_does_not_read_back() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12);
    let t = top(&mut m, &r, 0, r.gr_stall_mask());
    assert!(t.stall);
    assert_eq!(t.foreign, 0);
}

#[test]
fn top_without_stall_service_leaves_a_pending_disabled_stall_bit_alone() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn top_rejects_pri_error_reads_without_writes() {
    let r = routing();
    for register in [
        PMC_INTR_STALL,
        PMC_INTR_EN_STALL,
        PMC_INTR_NONSTALL,
        GR_NONSTALL_STATUS,
        CE_INTR_STATUS + 3 * CE_STRIDE,
    ] {
        for error in [0xbadf_1100, u32::MAX] {
            let mut m = Mock::default();
            m.set(PMC_INTR_STALL, r.gr_stall_mask() | 1 << 8);
            m.set(PMC_INTR_EN_STALL, r.gr_stall_mask() | 1 << 8);
            m.set(PMC_INTR_NONSTALL, r.nonstall_mask());
            m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
            m.set(register, error);
            let t = top(&mut m, &r, r.nonstall_mask(), r.gr_stall_mask());
            assert_eq!(
                t,
                Top::default(),
                "register {register:#x}, error {error:#x}"
            );
            assert!(
                m.writes.is_empty(),
                "register {register:#x}, error {error:#x}"
            );
        }
    }
}

#[test]
fn top_on_a_lost_gpu_does_nothing() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, u32::MAX);
    m.set(PMC_INTR_EN_STALL, u32::MAX);
    m.set(PMC_INTR_NONSTALL, u32::MAX);
    let t = top(&mut m, &r, r.nonstall_mask(), r.gr_stall_mask());
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

struct FailingBar0 {
    mock: Mock,
    fail_on_read: Option<u32>,
    fail_on_write: Option<u32>,
    failed: bool,
}

impl FailingBar0 {
    fn from_mock(mock: Mock) -> Self {
        Self {
            mock,
            fail_on_read: None,
            fail_on_write: None,
            failed: false,
        }
    }
}

impl Bar0 for FailingBar0 {
    fn rd(&mut self, a: u32) -> u32 {
        if self.failed || self.fail_on_read == Some(a) {
            self.failed = true;
            return u32::MAX;
        }
        self.mock.rd(a)
    }

    fn wr(&mut self, a: u32, v: u32) {
        if self.failed || self.fail_on_write == Some(a) {
            self.failed = true;
            return;
        }
        self.mock.wr(a, v);
    }

    fn failed(&self) -> bool {
        self.failed
    }
}

#[test]
fn top_irq_returns_unclaimed_without_writes_when_bar0_read_fails() {
    let r = routing();
    for fail_reg in [
        PMC_INTR_STALL,
        PMC_INTR_EN_STALL,
        PMC_INTR_NONSTALL,
        GR_NONSTALL_STATUS,
        CE_INTR_STATUS + 3 * CE_STRIDE,
    ] {
        for log_trip in [false, true] {
            let mut m = Mock::default();
            m.set(PMC_INTR_STALL, r.gr_stall_mask() | 1 << 8);
            m.set(PMC_INTR_EN_STALL, r.gr_stall_mask() | 1 << 8);
            m.set(PMC_INTR_NONSTALL, r.nonstall_mask());
            m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
            m.set(CE_INTR_STATUS + 3 * CE_STRIDE, NONSTALL_BIT);
            let mut io = FailingBar0::from_mock(m);
            io.fail_on_read = Some(fail_reg);

            let (t, action) = top_irq(&mut io, &r, r.nonstall_mask(), r.gr_stall_mask(), log_trip);
            assert_eq!(
                (t, action),
                (Top::default(), IrqResult::None),
                "fail_reg {fail_reg:#x}, log_trip {log_trip}"
            );
            assert!(
                io.mock.writes.is_empty(),
                "fail_reg {fail_reg:#x}, log_trip {log_trip}"
            );
        }
    }

    // Already-failed Io (e.g. storm-trip clear_owned hit frozen BAR0) does no reads or writes.
    let mut io = FailingBar0::from_mock(Mock::default());
    io.failed = true;
    let (t, action) = top_irq(&mut io, &r, r.nonstall_mask(), r.gr_stall_mask(), true);
    assert_eq!((t, action), (Top::default(), IrqResult::None));
    assert!(io.mock.reads.is_empty());
    assert!(io.mock.writes.is_empty());

    // PRI error readbacks also skip MSI_REARM and return unclaimed.
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 0xbadf_1100);
    let (t, action) = top_irq(&mut m, &r, r.nonstall_mask(), r.gr_stall_mask(), true);
    assert_eq!((t, action), (Top::default(), IrqResult::None));
    assert!(m.writes.is_empty());
}

#[test]
fn top_irq_rearms_msi_and_classifies_live_interrupts() {
    let r = routing();

    // Live spurious interrupt: still re-arms MSI, returns None.
    let mut m = Mock::default();
    let (t, action) = top_irq(&mut m, &r, r.nonstall_mask(), r.gr_stall_mask(), false);
    assert_eq!((t, action), (Top::default(), IrqResult::None));
    assert_eq!(m.writes, [(MSI_REARM, 0)]);

    // Live foreign stall interrupt: clears foreign bit, re-arms MSI, returns Handled.
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 8);
    m.set(PMC_INTR_EN_STALL, 1 << 8);
    let (t, action) = top_irq(&mut m, &r, r.nonstall_mask(), r.gr_stall_mask(), false);
    assert!(t.claimed && !t.stall && t.slots == 0 && t.foreign == 1 << 8);
    assert_eq!(action, IrqResult::Handled);
    assert_eq!(m.wrote(MSI_REARM), [0]);

    // Live non-stall event: clears source, re-arms MSI, returns WakeThread.
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12);
    m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
    let (t, action) = top_irq(&mut m, &r, r.nonstall_mask(), 0, false);
    assert_eq!(t.slots, 1 << SLOT_GR0);
    assert_eq!(action, IrqResult::WakeThread);
    assert_eq!(m.wrote(MSI_REARM), [0]);

    // Failed MSI_REARM write keeps the acknowledged slot for the thread and makes
    // no further BAR0 access after the failure.
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12);
    m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(MSI_REARM);
    let (t, action) = top_irq(&mut io, &r, r.nonstall_mask(), 0, false);
    assert_eq!(t.slots, 1 << SLOT_GR0);
    assert!(t.claimed);
    assert_eq!(action, IrqResult::WakeThread);
    assert_eq!(io.mock.wrote(GR_NONSTALL_STATUS), [NONSTALL_BIT]);
    assert!(io.mock.wrote(MSI_REARM).is_empty());
}

#[test]
fn top_irq_keeps_acknowledged_slots_when_a_later_servicing_write_fails() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12 | 1 << 10);
    m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
    m.set(CE_INTR_STATUS + 3 * CE_STRIDE, NONSTALL_BIT);
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(CE_INTR_STATUS + 3 * CE_STRIDE);
    let (t, action) = top_irq(&mut io, &r, r.nonstall_mask(), 0, false);
    assert_eq!(
        t.slots,
        1 << SLOT_GR0,
        "a refused CE acknowledgement is not recorded, while the earlier GR slot stays"
    );
    assert!(t.claimed);
    assert_eq!(action, IrqResult::WakeThread);
    assert_eq!(io.mock.wrote(GR_NONSTALL_STATUS), [NONSTALL_BIT]);
    assert!(io.mock.wrote(CE_INTR_STATUS + 3 * CE_STRIDE).is_empty());
    assert!(io.mock.wrote(MSI_REARM).is_empty());

    // A stall acknowledgement already made remains visible when a later write fails.
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, r.gr_stall_mask());
    m.set(PMC_INTR_EN_STALL, r.gr_stall_mask());
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(PMC_INTR_EN_CLEAR_STALL);
    let (t, action) = top_irq(&mut io, &r, r.nonstall_mask(), r.gr_stall_mask(), false);
    assert!(!t.stall);
    assert!(!t.claimed);
    assert_eq!(action, IrqResult::None);
    assert!(io.mock.wrote(MSI_REARM).is_empty());
}

#[test]
fn top_irq_records_no_slot_after_a_refused_acknowledgement() {
    let r = routing();
    // GR acknowledgement is refused: no slot is recorded and the later CE
    // source is not acknowledged or added either.
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12 | 1 << 10);
    m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
    m.set(CE_INTR_STATUS + 3 * CE_STRIDE, NONSTALL_BIT);
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(GR_NONSTALL_STATUS);
    let (t, action) = top_irq(&mut io, &r, r.nonstall_mask(), 0, false);
    assert_eq!(t.slots, 0);
    assert_eq!(action, IrqResult::None);
    assert!(io.mock.wrote(CE_INTR_STATUS + 3 * CE_STRIDE).is_empty());
    assert!(io.mock.wrote(MSI_REARM).is_empty());

    // A refused earlier CE acknowledgement stops the later CE source too.
    let mut r2 = Routing::NONE;
    r2.gr_bit = 12;
    r2.ce_bit[0] = 5;
    r2.ce_bit[1] = 6;
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 5 | 1 << 6);
    m.set(CE_INTR_STATUS, NONSTALL_BIT);
    m.set(CE_INTR_STATUS + CE_STRIDE, NONSTALL_BIT);
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(CE_INTR_STATUS);
    let (t, action) = top_irq(&mut io, &r2, r2.nonstall_mask(), 0, false);
    assert_eq!(t.slots, 0);
    assert_eq!(action, IrqResult::None);
    assert!(io.mock.wrote(CE_INTR_STATUS + CE_STRIDE).is_empty());
}

#[test]
fn top_irq_does_not_commit_a_refused_nonstall_mask_write() {
    let r = routing();
    let mut m = Mock::default();
    // GR acknowledges its source; CE reports no status and becomes stuck, but the
    // PMC enable clear for the stuck bit fails.
    m.set(PMC_INTR_NONSTALL, 1 << 12 | 1 << 10);
    m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(PMC_INTR_EN_CLEAR_NONSTALL);
    let (t, action) = top_irq(&mut io, &r, r.nonstall_mask(), r.gr_stall_mask(), false);
    assert_eq!(t.slots, 1 << SLOT_GR0);
    assert_eq!(
        t.stuck, 0,
        "a refused enable clear leaves the CE bit out of the committed mask"
    );
    assert!(t.claimed);
    assert_eq!(action, IrqResult::WakeThread);
    assert_eq!(io.mock.wrote(GR_NONSTALL_STATUS), [NONSTALL_BIT]);
    assert!(io.mock.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
    assert!(io.mock.wrote(MSI_REARM).is_empty());
}

#[test]
fn storm_guard_trips_only_above_the_limit_inside_one_window() {
    let (mut s, mut c) = (0u64, 0u32);
    let t0 = 5_000_000_000u64;
    let mut tripped = false;
    for i in 0..STORM_LIMIT {
        let (ns, nc, trip) = storm_tick(s, c, t0 + u64::from(i));
        s = ns;
        c = nc;
        tripped |= trip;
    }
    assert!(!tripped);
    assert_eq!(c, STORM_LIMIT);
    let (_, _, trip) = storm_tick(s, c, t0 + STORM_WINDOW_NS - 1);
    assert!(trip);
    let (ns, nc, trip) = storm_tick(s, c, t0 + STORM_WINDOW_NS);
    assert_eq!((ns, nc, trip), (t0 + STORM_WINDOW_NS, 1, false));
    assert_eq!(storm_tick(t0, 10, t0 - 1), (t0 - 1, 1, false));
}

#[test]
fn stall_guard_has_its_own_lower_limit() {
    let (mut s, mut c) = (0u64, 0u32);
    let mut trips = 0;
    for i in 0..=STALL_LIMIT {
        let (ns, nc, trip) = stall_tick(s, c, 1_000 + u64::from(i));
        s = ns;
        c = nc;
        trips += u32::from(trip);
    }
    assert_eq!(trips, 1);
    const { assert!(STALL_LIMIT < STORM_LIMIT) };
}

#[test]
fn packing() {
    assert_eq!(
        pack_source_enables(2, [7, 0x3f, 1, 0x15]),
        2 | (7 << 6) | (0x3f << 12) | (1 << 18) | (0x15 << 24)
    );
    assert_eq!(pack_seen(0b1011, 70_000), 0xffff_000b);
}

#[test]
fn parked_stall_bit_is_requeued_a_bounded_number_of_times() {
    let mut count = 0;
    let mut passes = 0;
    while let Some(next) = stall_requeue(count) {
        assert_eq!(next, count + 1);
        count = next;
        passes += 1;
        assert!(passes <= MAX_STALL_RETRIES, "unbounded requeue");
    }
    assert_eq!(passes, MAX_STALL_RETRIES);
    assert_eq!(stall_requeue(count), None);
    assert_eq!(stall_requeue(u32::MAX), None);
    // A re-enabled bit starts over.
    assert_eq!(stall_requeue(0), Some(1));
}

#[test]
fn rearm_stall_keeps_parked_when_the_enable_write_fails() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let active = RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: false,
        service_active: false,
    };
    let mut mock = Mock::default();
    mock.set(PMC_INTR_STALL, 0);
    let mut io = FailingBar0::from_mock(mock);
    io.fail_on_write = Some(PMC_INTR_EN_SET_STALL);
    let mut unparked = false;
    assert!(!rearm_stall(
        &mut io,
        owned_nonstall,
        owned_stall,
        || active,
        || unparked = true,
        |_| {},
    ));
    assert!(io.failed());
    assert!(unparked, "the caller is invoked before the enable write");
    assert!(io.mock.writes.is_empty());
}

#[test]
fn parked_stall_recheck_restores_parked_after_a_refused_enable() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let mut mock = Mock::default();
    mock.set(PMC_INTR_STALL, 0);
    let mut io = FailingBar0::from_mock(mock);
    io.fail_on_write = Some(PMC_INTR_EN_SET_STALL);
    let mut last = None;
    let mut parked = true;
    assert_eq!(
        recheck_parked_stall(
            &mut io,
            0,
            owned_stall,
            &mut last,
            5_000_000_000,
            parked_active,
            |p| parked = p,
            |_| {},
        ),
        ParkedRecheck::StillPending,
    );
    assert!(parked, "a refused enable leaves the stall parked for retry");
    assert!(io.failed());
    assert!(io.mock.writes.is_empty());
}

#[test]
fn rearm_stall_clears_owned_enables_when_tripped_flips_before_write() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: false,
        service_active: false,
    });
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
    mock.set(PMC_INTR_EN_STALL, 0);
    mock.set(PMC_INTR_STALL, 0);
    let mut io = RacingBar0 {
        mock,
        before_set_stall: Some(|m: &mut Mock| {
            let mut s = state.get();
            s.tripped = true;
            state.set(s);
            clear_owned(m, owned_nonstall, owned_stall);
        }),
    };
    let mut unparked = false;
    assert!(rearm_stall(
        &mut io,
        owned_nonstall,
        owned_stall,
        || state.get(),
        || unparked = true,
        |_| {},
    ));
    assert!(unparked);
    assert_eq!(io.mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
    assert_eq!(io.mock.rd(PMC_INTR_EN_NONSTALL) & owned_nonstall, 0);
    assert_eq!(
        io.mock.writes.last().copied(),
        Some((PMC_INTR_EN_CLEAR_STALL, owned_stall))
    );
}

#[test]
fn rearm_stall_keeps_the_parked_obligation_when_the_compensating_clear_fails() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: false,
        service_active: false,
    });
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
    mock.set(PMC_INTR_EN_STALL, owned_stall);
    mock.set(PMC_INTR_STALL, 0);
    let mut io = ClearFailBar0 {
        mock,
        state: &state,
        failed: false,
    };
    let mut unparked = false;
    assert!(!rearm_stall(
        &mut io,
        owned_nonstall,
        owned_stall,
        || state.get(),
        || unparked = true,
        |pending| {
            let mut s = state.get();
            s.clear_pending = pending;
            state.set(s);
        },
    ));
    assert!(
        unparked,
        "the enable write was issued before the trip was observed"
    );
    assert!(io.failed(), "the compensating clear did not reach BAR0");
    assert!(
        state.get().clear_pending,
        "the failed compensating clear stays pending for retry"
    );
    assert_eq!(
        io.mock.rd(PMC_INTR_EN_STALL) & owned_stall,
        owned_stall,
        "the owned stall enable is still set"
    );
}

#[test]
fn rearm_stall_retries_a_pending_compensating_clear_before_settling() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: true,
        lost: false,
        stall_off: false,
        clear_pending: true,
        service_active: false,
    });
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
    mock.set(PMC_INTR_EN_STALL, owned_stall);
    mock.set(PMC_INTR_STALL, 0);
    let mut unparked = false;
    assert!(rearm_stall(
        &mut mock,
        owned_nonstall,
        owned_stall,
        || state.get(),
        || unparked = true,
        |pending| {
            let mut s = state.get();
            s.clear_pending = pending;
            state.set(s);
        },
    ));
    assert!(!unparked, "a tripped channel is not re-enabled");
    assert!(!state.get().clear_pending);
    assert_eq!(mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
    assert_eq!(mock.rd(PMC_INTR_EN_NONSTALL) & owned_nonstall, 0);
    assert!(mock.wrote(PMC_INTR_EN_SET_STALL).is_empty());
    assert_eq!(mock.wrote(PMC_INTR_EN_CLEAR_STALL), [owned_stall]);
    assert_eq!(mock.wrote(PMC_INTR_EN_CLEAR_NONSTALL), [owned_nonstall]);

    // `lost` still prohibits MMIO even with a pending clear.
    let lost = core::cell::Cell::new(RearmState {
        on: false,
        tripped: true,
        lost: true,
        stall_off: false,
        clear_pending: true,
        service_active: false,
    });
    let mut quiet = Mock::default();
    assert!(rearm_stall(
        &mut quiet,
        owned_nonstall,
        owned_stall,
        || lost.get(),
        || unparked = true,
        |_| {},
    ));
    assert!(quiet.writes.is_empty(), "lost prohibits further MMIO");
}

#[test]
fn rearm_stall_clears_owned_stall_when_retrying_an_active_pending_clear() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: true,
        service_active: false,
    });
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
    mock.set(PMC_INTR_EN_STALL, owned_stall);
    mock.set(PMC_INTR_STALL, 0);
    let mut unparked = false;
    assert!(rearm_stall(
        &mut mock,
        owned_nonstall,
        owned_stall,
        || state.get(),
        || unparked = true,
        |pending| {
            let mut s = state.get();
            s.clear_pending = pending;
            state.set(s);
        },
    ));
    assert!(
        unparked,
        "an active stall is re-enabled after the retried clear"
    );
    assert!(!state.get().clear_pending);
    assert_eq!(mock.wrote(PMC_INTR_EN_CLEAR_STALL), [owned_stall]);
    assert!(mock.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
    assert_eq!(mock.wrote(PMC_INTR_EN_SET_STALL), [owned_stall]);
    assert_eq!(mock.rd(PMC_INTR_EN_STALL), owned_stall);
    assert_eq!(mock.rd(PMC_INTR_EN_NONSTALL), owned_nonstall);
}

#[test]
fn rearm_stall_keeps_pending_clear_when_the_retry_clear_fails() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: true,
        service_active: false,
    });
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_STALL, owned_stall);
    mock.set(PMC_INTR_STALL, 0);
    let mut io = FailingBar0::from_mock(mock);
    io.fail_on_write = Some(PMC_INTR_EN_CLEAR_STALL);
    let mut unparked = false;
    assert!(!rearm_stall(
        &mut io,
        owned_nonstall,
        owned_stall,
        || state.get(),
        || unparked = true,
        |pending| {
            let mut s = state.get();
            s.clear_pending = pending;
            state.set(s);
        },
    ));
    assert!(io.failed());
    assert!(
        state.get().clear_pending,
        "a failed retry clear stays pending"
    );
    assert!(!unparked);
    assert!(io.mock.wrote(PMC_INTR_EN_SET_STALL).is_empty());
}

#[test]
fn recheck_parked_stall_pending_clear_does_not_rearm_while_service_active() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    for (deferred, pending) in [(true, false), (false, true), (true, true)] {
        let state = core::cell::Cell::new(RearmState {
            on: true,
            tripped: false,
            lost: false,
            stall_off: false,
            clear_pending: true,
            service_active: false,
        });
        let parked = core::cell::Cell::new(true);
        let mut mock = Mock::default();
        mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
        mock.set(PMC_INTR_EN_STALL, owned_stall);
        mock.set(PMC_INTR_STALL, 0);
        let mut last = None;
        assert_eq!(
            recheck_parked_stall(
                &mut mock,
                owned_nonstall,
                owned_stall,
                &mut last,
                5_000_000_000,
                || ParkedStallState {
                    rearm: state.get(),
                    parked: parked.get(),
                    deferred,
                    pending,
                },
                |value| parked.set(value),
                |flag| {
                    let mut s = state.get();
                    s.clear_pending = flag;
                    state.set(s);
                },
            ),
            ParkedRecheck::Skipped,
            "deferred={deferred}, pending={pending}"
        );
        assert!(!state.get().clear_pending);
        assert_eq!(mock.wrote(PMC_INTR_EN_CLEAR_STALL), [owned_stall]);
        assert!(mock.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
        assert_eq!(mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
        assert!(mock.wrote(PMC_INTR_EN_SET_STALL).is_empty());
        assert!(parked.get());
    }
}

#[test]
fn recheck_parked_stall_retries_a_pending_compensating_clear_when_tripped() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: true,
        lost: false,
        stall_off: false,
        clear_pending: true,
        service_active: false,
    });
    let parked = core::cell::Cell::new(true);
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
    mock.set(PMC_INTR_EN_STALL, owned_stall);
    mock.set(PMC_INTR_STALL, 0);
    let mut last = None;
    assert_eq!(
        recheck_parked_stall(
            &mut mock,
            owned_nonstall,
            owned_stall,
            &mut last,
            5_000_000_000,
            || ParkedStallState {
                rearm: state.get(),
                parked: parked.get(),
                deferred: true,
                pending: true,
            },
            |value| parked.set(value),
            |pending| {
                let mut s = state.get();
                s.clear_pending = pending;
                state.set(s);
            },
        ),
        ParkedRecheck::Skipped
    );
    assert!(!state.get().clear_pending);
    assert_eq!(mock.wrote(PMC_INTR_EN_CLEAR_STALL), [owned_stall]);
    assert_eq!(mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
    assert!(mock.wrote(PMC_INTR_EN_SET_STALL).is_empty());
    assert!(parked.get());
}

#[test]
fn recheck_parked_stall_restores_parked_when_the_compensating_clear_fails() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: false,
        service_active: false,
    });
    let parked = core::cell::Cell::new(true);
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
    mock.set(PMC_INTR_EN_STALL, 0);
    mock.set(PMC_INTR_STALL, 0);
    let mut io = ClearFailBar0 {
        mock,
        state: &state,
        failed: false,
    };
    let mut last = None;
    assert_eq!(
        recheck_parked_stall(
            &mut io,
            owned_nonstall,
            owned_stall,
            &mut last,
            5_000_000_000,
            || ParkedStallState {
                rearm: state.get(),
                parked: parked.get(),
                deferred: false,
                pending: false,
            },
            |value| parked.set(value),
            |_| {},
        ),
        ParkedRecheck::StillPending
    );
    assert!(
        parked.get(),
        "a failed compensating clear keeps the stall parked"
    );
}

#[test]
fn rearm_stall_clears_owned_enables_when_on_flips_false_before_write() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: false,
        service_active: false,
    });
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
    mock.set(PMC_INTR_EN_STALL, 0);
    mock.set(PMC_INTR_STALL, 0);
    let mut io = RacingBar0 {
        mock,
        before_set_stall: Some(|m: &mut Mock| {
            let mut s = state.get();
            s.on = false;
            state.set(s);
            clear_owned(m, owned_nonstall, owned_stall);
        }),
    };
    let mut unparked = false;
    assert!(rearm_stall(
        &mut io,
        owned_nonstall,
        owned_stall,
        || state.get(),
        || unparked = true,
        |_| {},
    ));
    assert!(unparked);
    assert_eq!(io.mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
    assert_eq!(io.mock.rd(PMC_INTR_EN_NONSTALL) & owned_nonstall, 0);
    assert_eq!(
        io.mock.writes.last().copied(),
        Some((PMC_INTR_EN_CLEAR_STALL, owned_stall))
    );
}

#[test]
fn rearm_stall_clears_only_stall_enable_when_stall_off_flips_before_write() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: false,
        service_active: false,
    });
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
    mock.set(PMC_INTR_EN_STALL, 0);
    mock.set(PMC_INTR_STALL, 0);
    let mut io = RacingBar0 {
        mock,
        before_set_stall: Some(|m: &mut Mock| {
            let mut s = state.get();
            s.stall_off = true;
            state.set(s);
            clear_owned(m, 0, owned_stall);
        }),
    };
    let mut unparked = false;
    assert!(rearm_stall(
        &mut io,
        owned_nonstall,
        owned_stall,
        || state.get(),
        || unparked = true,
        |_| {},
    ));
    assert!(unparked);
    assert_eq!(io.mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
    assert_eq!(io.mock.rd(PMC_INTR_EN_NONSTALL), owned_nonstall);
    assert_eq!(
        io.mock.writes.last().copied(),
        Some((PMC_INTR_EN_CLEAR_STALL, owned_stall))
    );
    assert!(io.mock.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
}

#[test]
fn rearm_stall_honours_lost_when_stop_abandons_before_write() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let state = core::cell::Cell::new(RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: false,
        service_active: false,
    });
    let mut mock = Mock::default();
    mock.set(PMC_INTR_EN_STALL, 0);
    mock.set(PMC_INTR_STALL, 0);
    let mut io = RacingBar0 {
        mock,
        before_set_stall: Some(|_: &mut Mock| {
            let mut s = state.get();
            s.lost = true;
            s.on = false;
            state.set(s);
        }),
    };
    assert!(rearm_stall(
        &mut io,
        owned_nonstall,
        owned_stall,
        || state.get(),
        || {},
        |_| {},
    ));
    assert!(io.mock.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
    assert!(io.mock.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
    assert!(!rearm_needs_clear(RearmState {
        on: false,
        tripped: true,
        lost: true,
        stall_off: false,
        clear_pending: false,
        service_active: false,
    }));
}

#[test]
fn rearm_stall_enables_when_clear_and_keeps_parked_when_pending() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let active = RearmState {
        on: true,
        tripped: false,
        lost: false,
        stall_off: false,
        clear_pending: false,
        service_active: false,
    };

    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 0);
    let mut unparked = false;
    assert!(rearm_stall(
        &mut m,
        owned_nonstall,
        owned_stall,
        || active,
        || unparked = true,
        |_| {},
    ));
    assert!(unparked);
    assert_eq!(m.rd(PMC_INTR_EN_STALL), owned_stall);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());

    for pending in [owned_stall, u32::MAX, 0xbad0_0000, 0xbadf_1100] {
        let mut m = Mock::default();
        m.set(PMC_INTR_STALL, pending);
        let mut unparked = false;
        assert!(!rearm_stall(
            &mut m,
            owned_nonstall,
            owned_stall,
            || active,
            || unparked = true,
            |_| {},
        ));
        assert!(!unparked);
        assert!(m.writes.is_empty());
    }

    for inactive in [
        RearmState {
            on: false,
            tripped: false,
            lost: false,
            stall_off: false,
            clear_pending: false,
            service_active: false,
        },
        RearmState {
            on: true,
            tripped: true,
            lost: false,
            stall_off: false,
            clear_pending: false,
            service_active: false,
        },
        RearmState {
            on: true,
            tripped: false,
            lost: true,
            stall_off: false,
            clear_pending: false,
            service_active: false,
        },
        RearmState {
            on: true,
            tripped: false,
            lost: false,
            stall_off: true,
            clear_pending: false,
            service_active: false,
        },
    ] {
        let mut m = Mock::default();
        let mut unparked = false;
        assert!(rearm_stall(
            &mut m,
            owned_nonstall,
            owned_stall,
            || inactive,
            || unparked = true,
            |_| {},
        ));
        assert!(!unparked);
        assert!(m.writes.is_empty());
    }
}

fn parked_active() -> ParkedStallState {
    ParkedStallState {
        rearm: RearmState {
            on: true,
            tripped: false,
            lost: false,
            stall_off: false,
            clear_pending: false,
            service_active: false,
        },
        parked: true,
        deferred: false,
        pending: false,
    }
}

#[test]
fn stall_recheck_due_honours_interval_and_initial_check() {
    assert!(stall_recheck_due(None, 0, STALL_RECHECK_INTERVAL_NS));
    assert!(!stall_recheck_due(Some(0), 0, STALL_RECHECK_INTERVAL_NS));
    assert!(!stall_recheck_due(
        Some(1_000),
        1_000 + STALL_RECHECK_INTERVAL_NS - 1,
        STALL_RECHECK_INTERVAL_NS,
    ));
    assert!(stall_recheck_due(
        Some(1_000),
        1_000 + STALL_RECHECK_INTERVAL_NS,
        STALL_RECHECK_INTERVAL_NS,
    ));
    assert!(stall_recheck_due(
        Some(1_000),
        999,
        STALL_RECHECK_INTERVAL_NS
    ));
}

#[test]
fn parked_stall_recheck_rearms_when_clear_in_stall_only_mode() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 0);
    let mut last = None;
    let mut unparked = 0u32;
    let mut reparked = 0u32;
    let t0 = 5_000_000_000u64;

    assert_eq!(
        recheck_parked_stall(
            &mut m,
            0,
            owned_stall,
            &mut last,
            t0,
            parked_active,
            |parked| {
                if parked {
                    reparked += 1;
                } else {
                    unparked += 1;
                }
            },
            |_| {},
        ),
        ParkedRecheck::Rearmed,
    );
    assert_eq!(unparked, 1);
    assert_eq!(reparked, 0);
    assert_eq!(last, Some(t0));
    assert_eq!(m.rd(PMC_INTR_EN_STALL), owned_stall);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
}

#[test]
fn parked_stall_recheck_preserves_a_fresh_stall_and_rearms_once_clear() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let t0 = 5_000_000_000u64;
    let mut mock = Mock::default();
    mock.set(PMC_INTR_STALL, 0);
    let mut io = RacingBar0 {
        mock,
        before_set_stall: Some(|m: &mut Mock| {
            // The source becomes pending between the initial read and the enable write.
            m.set(PMC_INTR_STALL, owned_stall);
        }),
    };
    let mut last = None;
    let mut parked = true;
    assert_eq!(
        recheck_parked_stall(
            &mut io,
            0,
            owned_stall,
            &mut last,
            t0,
            parked_active,
            |p| parked = p,
            |_| {},
        ),
        ParkedRecheck::StillPending,
    );
    assert!(parked, "a fresh GR stall keeps the source parked");
    assert_eq!(
        io.mock.rd(PMC_INTR_EN_STALL) & owned_stall,
        0,
        "the owned enable must be cleared when a fresh GR stall is pending"
    );
    assert_eq!(
        io.mock.rd(PMC_INTR_STALL),
        owned_stall,
        "the fresh GR stall bit itself must be preserved"
    );
    assert_eq!(io.mock.wrote(PMC_INTR_EN_CLEAR_STALL), [owned_stall]);
    assert_eq!(last, Some(t0));

    // Once the GR stall bit clears, the next due recheck re-enables it.
    io.mock.set(PMC_INTR_STALL, 0);
    let t1 = t0 + STALL_RECHECK_INTERVAL_NS;
    assert_eq!(
        recheck_parked_stall(
            &mut io,
            0,
            owned_stall,
            &mut last,
            t1,
            parked_active,
            |p| parked = p,
            |_| {},
        ),
        ParkedRecheck::Rearmed,
    );
    assert!(!parked);
    assert_eq!(io.mock.rd(PMC_INTR_EN_STALL), owned_stall);
    assert_eq!(last, Some(t1));
}

#[test]
fn parked_stall_recheck_stays_parked_when_pending_and_rate_limits() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let t0 = 10_000_000_000u64;

    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, owned_stall);
    let mut last = None;
    let mut parked = true;
    assert_eq!(
        recheck_parked_stall(
            &mut m,
            0,
            owned_stall,
            &mut last,
            t0,
            parked_active,
            |p| { parked = p },
            |_| {},
        ),
        ParkedRecheck::StillPending,
    );
    assert!(parked);
    assert_eq!(last, Some(t0));
    assert!(m.writes.is_empty());

    // Source clears, but recheck is still inside the rate-limit interval: no BAR0 read or rearm.
    m.set(PMC_INTR_STALL, 0);
    m.reads.clear();
    assert_eq!(
        recheck_parked_stall(
            &mut m,
            0,
            owned_stall,
            &mut last,
            t0 + STALL_RECHECK_INTERVAL_NS - 1,
            parked_active,
            |p| parked = p,
            |_| {},
        ),
        ParkedRecheck::RateLimited,
    );
    assert!(parked);
    assert_eq!(last, Some(t0));
    assert!(m.reads.is_empty());
    assert!(m.writes.is_empty());

    // Once the interval elapses, the clear source is re-armed.
    let t1 = t0 + STALL_RECHECK_INTERVAL_NS;
    assert_eq!(
        recheck_parked_stall(
            &mut m,
            0,
            owned_stall,
            &mut last,
            t1,
            parked_active,
            |p| { parked = p },
            |_| {},
        ),
        ParkedRecheck::Rearmed,
    );
    assert!(!parked);
    assert_eq!(last, Some(t1));
    assert_eq!(m.rd(PMC_INTR_EN_STALL), owned_stall);

    // PRI error / all-ones read stays parked without writing BAR0.
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, u32::MAX);
    let mut last = None;
    let mut parked = true;
    assert_eq!(
        recheck_parked_stall(
            &mut m,
            0,
            owned_stall,
            &mut last,
            t0,
            parked_active,
            |p| { parked = p },
            |_| {},
        ),
        ParkedRecheck::StillPending,
    );
    assert!(parked);
    assert_eq!(last, Some(t0));
    assert!(m.writes.is_empty());
}

#[test]
fn parked_stall_recheck_honours_guards_and_in_flight_flags() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let base = parked_active();
    let cases = [
        (
            owned_stall,
            ParkedStallState {
                parked: false,
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                deferred: true,
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                pending: true,
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                rearm: RearmState {
                    stall_off: true,
                    ..base.rearm
                },
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                rearm: RearmState {
                    on: false,
                    ..base.rearm
                },
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                rearm: RearmState {
                    tripped: true,
                    ..base.rearm
                },
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                rearm: RearmState {
                    lost: true,
                    ..base.rearm
                },
                ..base
            },
        ),
        (0, base),
    ];

    for (mask, state) in cases {
        let mut m = Mock::default();
        m.set(PMC_INTR_STALL, 0);
        let mut last = None;
        let mut touched = false;
        assert_eq!(
            recheck_parked_stall(
                &mut m,
                r.nonstall_mask(),
                mask,
                &mut last,
                5_000_000_000,
                || state,
                |_| touched = true,
                |_| {},
            ),
            ParkedRecheck::Skipped,
            "state {state:?}, mask {mask:#x}"
        );
        assert!(!touched);
        assert_eq!(last, None);
        assert!(m.reads.is_empty());
        assert!(m.writes.is_empty());
    }
}

#[test]
fn parked_stall_recheck_clears_enable_on_concurrent_trip_stop_or_stall_off() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();

    // Concurrent storm trip clears both owned_nonstall and owned_stall.
    {
        let state = core::cell::Cell::new(parked_active());
        let mut mock = Mock::default();
        mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
        mock.set(PMC_INTR_STALL, 0);
        let mut io = RacingBar0 {
            mock,
            before_set_stall: Some(|m: &mut Mock| {
                let mut s = state.get();
                s.rearm.tripped = true;
                state.set(s);
                clear_owned(m, owned_nonstall, owned_stall);
            }),
        };
        let mut last = None;
        assert_eq!(
            recheck_parked_stall(
                &mut io,
                owned_nonstall,
                owned_stall,
                &mut last,
                5_000_000_000,
                || state.get(),
                |_| {},
                |_| {},
            ),
            ParkedRecheck::Skipped,
        );
        assert_eq!(io.mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
        assert_eq!(io.mock.rd(PMC_INTR_EN_NONSTALL) & owned_nonstall, 0);
    }

    // Concurrent stop (`on` -> false) clears both owned enables.
    {
        let state = core::cell::Cell::new(parked_active());
        let mut mock = Mock::default();
        mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
        mock.set(PMC_INTR_STALL, 0);
        let mut io = RacingBar0 {
            mock,
            before_set_stall: Some(|m: &mut Mock| {
                let mut s = state.get();
                s.rearm.on = false;
                state.set(s);
                clear_owned(m, owned_nonstall, owned_stall);
            }),
        };
        let mut last = None;
        assert_eq!(
            recheck_parked_stall(
                &mut io,
                owned_nonstall,
                owned_stall,
                &mut last,
                5_000_000_000,
                || state.get(),
                |_| {},
                |_| {},
            ),
            ParkedRecheck::Skipped,
        );
        assert_eq!(io.mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
        assert_eq!(io.mock.rd(PMC_INTR_EN_NONSTALL) & owned_nonstall, 0);
    }

    // Concurrent abandoned stop (`lost` -> true) does not write clear registers.
    {
        let state = core::cell::Cell::new(parked_active());
        let mut mock = Mock::default();
        mock.set(PMC_INTR_STALL, 0);
        let mut io = RacingBar0 {
            mock,
            before_set_stall: Some(|_: &mut Mock| {
                let mut s = state.get();
                s.rearm.lost = true;
                s.rearm.on = false;
                state.set(s);
            }),
        };
        let mut last = None;
        assert_eq!(
            recheck_parked_stall(
                &mut io,
                owned_nonstall,
                owned_stall,
                &mut last,
                5_000_000_000,
                || state.get(),
                |_| {},
                |_| {},
            ),
            ParkedRecheck::Skipped,
        );
        assert!(io.mock.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
        assert!(io.mock.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
    }

    // Concurrent GR stall storm guard (`stall_off` -> true) re-parks and clears only owned_stall,
    // leaving owned_nonstall enabled.
    {
        let state = core::cell::Cell::new(parked_active());
        let mut mock = Mock::default();
        mock.set(PMC_INTR_EN_NONSTALL, owned_nonstall);
        mock.set(PMC_INTR_STALL, 0);
        let mut io = RacingBar0 {
            mock,
            before_set_stall: Some(|m: &mut Mock| {
                let mut s = state.get();
                s.rearm.stall_off = true;
                state.set(s);
                clear_owned(m, 0, owned_stall);
            }),
        };
        let mut last = None;
        let mut parked = true;
        assert_eq!(
            recheck_parked_stall(
                &mut io,
                owned_nonstall,
                owned_stall,
                &mut last,
                5_000_000_000,
                || state.get(),
                |p| parked = p,
                |_| {},
            ),
            ParkedRecheck::Skipped,
        );
        assert!(parked);
        assert_eq!(io.mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
        assert_eq!(io.mock.rd(PMC_INTR_EN_NONSTALL), owned_nonstall);
    }

    // Concurrent `stall_off` + `lost` re-parks without writing clear registers.
    {
        let state = core::cell::Cell::new(parked_active());
        let mut mock = Mock::default();
        mock.set(PMC_INTR_STALL, 0);
        let mut io = RacingBar0 {
            mock,
            before_set_stall: Some(|_: &mut Mock| {
                let mut s = state.get();
                s.rearm.stall_off = true;
                s.rearm.lost = true;
                state.set(s);
            }),
        };
        let mut last = None;
        let mut parked = true;
        assert_eq!(
            recheck_parked_stall(
                &mut io,
                owned_nonstall,
                owned_stall,
                &mut last,
                5_000_000_000,
                || state.get(),
                |p| parked = p,
                |_| {},
            ),
            ParkedRecheck::Skipped,
        );
        assert!(parked);
        assert!(io.mock.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
        assert!(io.mock.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
    }
}

#[test]
fn rate_tick_with_zero_limit_trips_on_first_event() {
    assert_eq!(rate_tick(0, 0, 1_000, STORM_WINDOW_NS, 0), (1_000, 1, true));
    assert_eq!(
        rate_tick(1_000, 1, 1_000 + STORM_WINDOW_NS, STORM_WINDOW_NS, 0),
        (1_000 + STORM_WINDOW_NS, 1, true)
    );
}

#[test]
fn rate_tick_fixed_window_resets_at_boundary_even_across_adjacent_bursts() {
    let t0 = 1_000_000_000u64;
    let (mut start, mut count) = (0u64, 0u32);
    // 1 event at t0 + 499 events at t0 + 99 ms: fills the fixed 100 ms bucket without tripping.
    let (s, c, tripped) = rate_tick(start, count, t0, STORM_WINDOW_NS, STALL_LIMIT);
    assert!(!tripped);
    start = s;
    count = c;
    for _ in 1..STALL_LIMIT {
        let (s, c, tripped) = rate_tick(
            start,
            count,
            t0 + STORM_WINDOW_NS - 1_000_000,
            STORM_WINDOW_NS,
            STALL_LIMIT,
        );
        assert!(!tripped);
        start = s;
        count = c;
    }
    assert_eq!(count, STALL_LIMIT);
    // At t0 + 100 ms the fixed window resets cleanly and permits a new bucket of STALL_LIMIT events.
    let (s, c, tripped) = rate_tick(
        start,
        count,
        t0 + STORM_WINDOW_NS,
        STORM_WINDOW_NS,
        STALL_LIMIT,
    );
    assert!(!tripped);
    assert_eq!((s, c), (t0 + STORM_WINDOW_NS, 1));
    // One more event above STALL_LIMIT in the new bucket trips immediately.
    start = s;
    count = c;
    for _ in 1..STALL_LIMIT {
        let (s, c, tripped) = rate_tick(
            start,
            count,
            t0 + STORM_WINDOW_NS + 1,
            STORM_WINDOW_NS,
            STALL_LIMIT,
        );
        assert!(!tripped);
        start = s;
        count = c;
    }
    let (_, _, tripped) = rate_tick(
        start,
        count,
        t0 + STORM_WINDOW_NS + 2,
        STORM_WINDOW_NS,
        STALL_LIMIT,
    );
    assert!(tripped);
}

#[test]
fn rate_tick_trips_when_event_exceeds_u32_max_limit_in_same_window() {
    let t0 = 5_000_000_000u64;
    let (s, c, tripped) = rate_tick(t0, u32::MAX - 1, t0 + 1, STORM_WINDOW_NS, u32::MAX);
    assert_eq!((s, c, tripped), (t0, u32::MAX, false));

    let (s2, c2, tripped2) = rate_tick(s, c, t0 + 2, STORM_WINDOW_NS, u32::MAX);
    assert_eq!((s2, c2, tripped2), (t0, u32::MAX, true));
}
