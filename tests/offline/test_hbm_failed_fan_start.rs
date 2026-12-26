#![allow(unused_unsafe)] // The kernel's FFI calls are safe functions here.
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{hbm_clock::*, registers::RegisterIo};
use std::cell::{Cell, RefCell};

const STOCK: u32 = 0x0001_4102;
const RAISED: u32 = 0x0001_4e02;

thread_local! {
    static REQUESTED: Cell<u8> = const { Cell::new(0) };
    static UNKNOWN: Cell<bool> = const { Cell::new(false) };
    static LOGS: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
}

mod rmapi_node {
    pub fn hbm_clock_unknown(_: u32) -> bool {
        super::UNKNOWN.get()
    }
    pub fn set_hbm_clock_unknown(_: u32, unknown: bool) {
        super::UNKNOWN.set(unknown);
    }
    pub fn hbm_sched_held_mask(_: u32) -> u32 {
        0
    }
}

fn nv_rs_pci_gpu_id(_: u32) -> u32 {
    0
}
fn nv_rs_os_busy_us(_: u32) {}
fn nv_rs_rmapi_node_trylock() -> i32 {
    panic!("no scheduler hold to release")
}
fn nv_rs_rmapi_node_unlock() {}
fn restore_hbm_pfifo_sched(_: &mut LockedGpuRegisters, _: u32, _: u32, _: u32) {}
fn nv_rs_hbm_clock_log(_: u32, _: u32, _: u32, to_ndiv: u32, _: u32) {
    LOGS.with_borrow_mut(|logs| logs.push((HbmOutcome::Unlocked as u32, to_ndiv)));
}
fn nv_rs_hbm_clock_outcome_log(outcome: u32, requested: u32, _: u32, _: u32, _: u32, _: u32) {
    LOGS.with_borrow_mut(|logs| logs.push((outcome, requested)));
}
fn effective_v100_hbm_ndiv(_: u32) -> HbmNdivSnapshot {
    HbmNdivSnapshot { ndiv: REQUESTED.get(), map_entry: None, map_hash: 0, global_gen: 0, map_gen: 0 }
}

/// The core's register model with a record of every write.
struct LockedGpuRegisters {
    gpu: MockGv100,
    retained: Option<HbmCoeff>,
    writes: Vec<(u32, u32)>,
    lose_lock_on_write: bool,
    /// A fault that begins when the saved clock is restored.
    after_restore: Option<fn(&mut LockedGpuRegisters)>,
}

impl LockedGpuRegisters {
    fn retained_gv100_hbm(&self) -> Option<HbmCoeff> {
        self.retained
    }
    fn set_retained_gv100_hbm(&mut self, coeff: Option<HbmCoeff>) {
        self.retained = coeff;
        if let (None, Some(fault)) = (coeff, self.after_restore.take()) {
            fault(self);
        }
    }
    fn pci_token(&self) -> u32 {
        0
    }

    fn with_stock_clock() -> Self {
        Self {
            gpu: MockGv100::new(65), retained: None, writes: Vec::new(), lose_lock_on_write: false, after_restore: None,
        }
    }
}

impl RegisterIo for LockedGpuRegisters {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.gpu.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        if self.lose_lock_on_write {
            self.gpu.cfg = [0; FBPA_COUNT];
        }
        self.gpu.write32(offset, value)
    }
}

/* PRODUCTION */

struct Open {
    /// The fan start succeeded, so the open goes on.
    goes_on: bool,
    /// The PMU confirmed the precharge time.
    precharged: bool,
    /// `v100_hbm_ndiv`.
    requested: u8,
    /// An earlier runtime left the memory clock unknown.
    inherited: bool,
    survey_fails: bool,
    lose_lock_on_write: bool,
}

const FAILED: Open = Open {
    goes_on: false,
    precharged: true,
    requested: 0,
    inherited: false,
    survey_fails: false,
    lose_lock_on_write: false,
};

/// Runs the HBM start and the teardown. Returns the register writes, whether the clock is unknown
/// afterwards, and the log lines as (outcome, NDIV).
fn run(open: Open) -> (Vec<(u32, u32)>, bool, Vec<(u32, u32)>) {
    REQUESTED.set(open.requested);
    UNKNOWN.set(open.inherited);
    LOGS.take();
    let mut regs = LockedGpuRegisters::with_stock_clock();
    regs.lose_lock_on_write = open.lose_lock_on_write;
    if open.survey_fails {
        regs.gpu.cfg[3] = 0;
    }
    let (mut session, _) = runtime_hbm_startup(&mut regs, open.goes_on, open.precharged);
    runtime_hbm_teardown(&mut regs, &mut session);
    assert!(!regs.gpu.read_forbidden);
    (regs.writes, UNKNOWN.get(), LOGS.take())
}

#[test]
fn a_failed_fan_start_writes_no_memory_clock() {
    for requested in [0, 78] {
        for survey_fails in [false, true] {
            // A write would lose the lock and leave the clock unknown.
            let open = Open { requested, survey_fails, lose_lock_on_write: true, ..FAILED };
            assert_eq!(run(open), (vec![], false, vec![]), "{requested} {survey_fails}");
        }
    }
}

#[test]
fn a_failed_fan_start_still_restores_a_clock_that_an_earlier_runtime_left_unknown() {
    let unknown = HbmOutcome::ClockUnknown as u32;
    for requested in [0, 78] {
        let open = Open { requested, inherited: true, ..FAILED };
        assert_eq!(run(open), (vec![(HBMPLL_COEFF_MC, STOCK)], false, vec![]));
        let open = Open { requested, inherited: true, lose_lock_on_write: true, ..FAILED };
        assert_eq!(run(open), (vec![(HBMPLL_COEFF_MC, STOCK)], true, vec![(unknown, 65)]));
        // Without a baseline there is nothing to restore, and the clock stays unknown.
        let open = Open { requested, inherited: true, survey_fails: true, ..FAILED };
        assert_eq!(run(open), (vec![], true, vec![]));
    }
}

#[test]
fn an_unconfirmed_precharge_writes_no_memory_clock_until_the_next_start() {
    let refused = HbmOutcome::PrechargeUnconfirmed as u32;
    for requested in [0, 78] {
        for survey_fails in [false, true] {
            let open = Open { goes_on: true, precharged: false, requested, survey_fails, ..FAILED };
            assert_eq!(run(open), (vec![], false, vec![(refused, requested.into())]));
            // A clock that an earlier runtime left unknown is not restored either. A survey names it.
            let open = Open { goes_on: true, precharged: false, inherited: true, requested, survey_fails, ..FAILED };
            assert_eq!(run(open), (vec![], survey_fails, vec![(refused, requested.into())]));
        }
    }
}

#[test]
fn a_successful_start_and_its_close_write_as_before() {
    let (disabled, unlocked) = (HbmOutcome::Disabled as u32, HbmOutcome::Unlocked as u32);
    for inherited in [false, true] {
        let open = Open { goes_on: true, inherited, ..FAILED };
        assert_eq!(run(open), (vec![(HBMPLL_COEFF_MC, STOCK)], false, vec![(disabled, 0)]));
        let open = Open { goes_on: true, inherited, requested: 78, ..FAILED };
        let writes = vec![(HBMPLL_COEFF_MC, RAISED), (HBMPLL_COEFF_MC, STOCK)];
        assert_eq!(run(open), (writes, false, vec![(unlocked, 78)]));
    }
}

mod bar1_bringup {
    #[derive(Debug, PartialEq, Eq)]
    pub enum RuntimeHoldError { Startup(i32) }
}

fn failed_restore() -> LockedGpuRegisters {
    (REQUESTED.set(78), UNKNOWN.set(false), LOGS.take());
    let mut regs = LockedGpuRegisters::with_stock_clock();
    let (mut session, _) = runtime_hbm_startup(&mut regs, true, true);
    assert_eq!(regs.writes, [(HBMPLL_COEFF_MC, RAISED)]);
    // Fail the canary before the teardown writes, leaving the raised clock on the card.
    regs.gpu.boot0 = 0xbadf_1100;
    runtime_hbm_teardown(&mut regs, &mut session);
    assert!(UNKNOWN.get() && regs.gpu.coeff[0] == RAISED);
    regs.writes.clear();
    regs
}

#[test]
fn retained_clock_recovers_waits_and_keeps_baseline() {
    let w = |c| (HBMPLL_COEFF_MC, c);
    // Zero request on a healthy reopen restores the factory baseline and clears retained state.
    let mut regs = failed_restore();
    (regs.gpu.boot0, _) = (BOOT0_GV100, REQUESTED.set(0));
    let (mut s, _) = runtime_hbm_startup(&mut regs, true, true);
    assert_eq!((s.baseline, regs.retained, regs.writes.as_slice()), (Some(HbmCoeff(STOCK)), None, &[w(STOCK)][..]));
    runtime_hbm_teardown(&mut regs, &mut s);
    assert!(!UNKNOWN.get() && regs.gpu.coeff[0] == STOCK);

    // A failed canary recovery keeps the saved clock; once healthy, 82 restores STOCK first.
    let mut regs = failed_restore();
    REQUESTED.set(82);
    let (mut s, _) = runtime_hbm_startup(&mut regs, true, true);
    assert!(s.write_inhibited() && !s.is_clock_verified(true) && regs.writes.is_empty());
    runtime_hbm_teardown(&mut regs, &mut s);
    assert_eq!(regs.retained, Some(HbmCoeff(STOCK)));
    regs.gpu.boot0 = BOOT0_GV100;
    let (mut s, _) = runtime_hbm_startup(&mut regs, true, true);
    assert_eq!(regs.writes, [w(STOCK), w(HbmCoeff(STOCK).with_ndiv(82).0)]);
    runtime_hbm_teardown(&mut regs, &mut s);
    assert!(!UNKNOWN.get() && regs.gpu.coeff[0] == STOCK);

    // Unconfirmed precharge keeps retained; a failed fan start still restores on teardown.
    let mut regs = failed_restore();
    regs.gpu.boot0 = BOOT0_GV100;
    let (mut s, _) = runtime_hbm_startup(&mut regs, true, false);
    runtime_hbm_teardown(&mut regs, &mut s);
    assert!(regs.writes.is_empty() && regs.retained == Some(HbmCoeff(STOCK)));
    let (mut s, _) = runtime_hbm_startup(&mut regs, false, true);
    assert!(regs.writes.is_empty());
    runtime_hbm_teardown(&mut regs, &mut s);
    assert_eq!((regs.writes.as_slice(), regs.retained, UNKNOWN.get()), (&[w(STOCK)][..], None, false));

    // A failed lock on the startup retry refuses work (-5) and keeps the saved clock across teardown.
    let mut regs = failed_restore();
    (regs.gpu.boot0, regs.lose_lock_on_write) = (BOOT0_GV100, true);
    REQUESTED.set(82);
    let (mut s, _) = runtime_hbm_startup(&mut regs, true, true);
    let mut res = Ok(());
    assert!(!hbm_work_allowed(&s, &mut res) && res == Err(bar1_bringup::RuntimeHoldError::Startup(-5)));
    assert_eq!(regs.writes, [w(STOCK)]);
    runtime_hbm_teardown(&mut regs, &mut s);
    assert_eq!((regs.writes.as_slice(), regs.retained, UNKNOWN.get()), (&[w(STOCK), w(STOCK)][..], Some(HbmCoeff(STOCK)), true));
}

#[test]
fn unverified_clock_and_reopen_refuse_work_but_survey_refusal_allows_it() {
    (REQUESTED.set(78), UNKNOWN.set(false));
    let mut regs = LockedGpuRegisters::with_stock_clock();
    regs.gpu.cfg[3] = 0;
    let (s, _) = runtime_hbm_startup(&mut regs, true, true);
    assert!(regs.writes.is_empty() && hbm_work_allowed(&s, &mut Ok(())));

    let mut regs = LockedGpuRegisters::with_stock_clock();
    regs.lose_lock_on_write = true;
    let (mut s, _) = runtime_hbm_startup(&mut regs, true, true);
    let mut res = Ok(());
    assert_eq!(regs.writes, [(HBMPLL_COEFF_MC, RAISED), (HBMPLL_COEFF_MC, STOCK)]);
    assert!(!hbm_work_allowed(&s, &mut res) && res == Err(bar1_bringup::RuntimeHoldError::Startup(-5)));
    runtime_hbm_teardown(&mut regs, &mut s);
    assert!(UNKNOWN.get() && regs.retained == Some(HbmCoeff(STOCK)));
    let (s, _) = runtime_hbm_startup(&mut regs, true, false);
    assert!(!hbm_work_allowed(&s, &mut Ok(())));
    regs.retained = None;
    let (s, _) = runtime_hbm_startup(&mut regs, true, true);
    assert!(!hbm_work_allowed(&s, &mut Ok(())));
    UNKNOWN.set(false);
}

#[test]
fn after_a_verified_restore_only_a_new_failed_clock_change_refuses_work() {
    let survey_fails = |regs: &mut LockedGpuRegisters| regs.gpu.boot0 = 0xbadf_1100;
    let fuses_fail = |regs: &mut LockedGpuRegisters| regs.gpu.fbio_fuse = 0xbadf_1100;
    let lock_fails = |regs: &mut LockedGpuRegisters| regs.lose_lock_on_write = true;
    let faults: [(u8, fn(&mut LockedGpuRegisters), bool, bool); 5] = [
        (0, survey_fails, true, false), (78, survey_fails, true, false),
        (0, fuses_fail, true, true), (78, fuses_fail, true, true), (78, lock_fails, false, false),
    ];
    for (requested, fault, allowed, restored) in faults {
        let mut regs = failed_restore();
        (regs.gpu.boot0, regs.after_restore) = (BOOT0_GV100, Some(fault));
        REQUESTED.set(requested);
        let (mut s, _) = runtime_hbm_startup(&mut regs, true, true);
        assert!(regs.after_restore.is_none() && regs.writes[0] == (HBMPLL_COEFF_MC, STOCK));
        assert_eq!((regs.writes.len(), hbm_work_allowed(&s, &mut Ok(()))), (if allowed { 1 } else { 3 }, allowed));
        runtime_hbm_teardown(&mut regs, &mut s);
        assert_eq!((UNKNOWN.get(), regs.retained), (!restored, (!restored).then_some(HbmCoeff(STOCK))));
    }
}
