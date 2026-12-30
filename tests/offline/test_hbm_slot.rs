#![allow(dead_code)] // Extracts the slot implementation, including accessors for other callers.
use core::sync::atomic::{AtomicU32, Ordering};
use nv_rs_core::gpu::hbm_clock::HbmBackoffReason;

struct Gpus { live: Option<u32> }
impl Gpus {
    fn facts(&self, gpu_id: u32) -> Option<()> {
        (self.live == Some(gpu_id)).then_some(())
    }
}
pub struct Node {
    gpus: Gpus,
}
fn valid(node: *mut Node) -> bool {
    !node.is_null()
}

/* SLOTS */

#[test]
fn a_zero_pci_key_owns_a_slot_and_reclaims_it_on_removal() {
    assert!(reserve_hbm_instability_slot(0));
    signal_hbm_instability(0, HbmBackoffReason::EccDbe);
    assert_eq!(hbm_instability_epoch(0), 1);
    assert_eq!(hbm_instability_epoch(1), 0);
    for id in 1..HBM_INSTABILITY_SLOTS as u32 {
        assert!(reserve_hbm_instability_slot(id));
    }
    assert!(!reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));
    let mut node = Node { gpus: Gpus { live: Some(0) } };
    // SAFETY: the fixture owns the node and all test operations use one thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(&mut node, 0) };
    assert_eq!(hbm_instability_epoch(0), 1);
    assert!(!reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));

    set_hbm_clock_unknown(0, true);
    // SAFETY: the fixture owns the node and all test operations use one thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(&mut node, 0) };
    assert!(hbm_clock_unknown(0));
    assert_eq!(hbm_instability_epoch(0), 1);

    node.gpus.live = None;
    // SAFETY: the fixture owns the node and all test operations use one thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(&mut node, 0) };
    assert!(hbm_clock_unknown(0));
    assert_eq!(hbm_instability_epoch(0), 0);
    assert!(!reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));

    set_hbm_clock_unknown(0, false);
    // SAFETY: the fixture owns the node and all test operations use one thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(&mut node, 0) };
    assert_eq!(hbm_instability_epoch(0), 0);
    assert!(reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));
    assert!(!reserve_hbm_instability_slot(0));
    for id in 1..=HBM_INSTABILITY_SLOTS as u32 {
        reset_hbm_instability_slot(id);
    }
}

#[test]
fn a_missing_pci_token_does_not_get_a_slot() {
    assert!(!reserve_hbm_instability_slot(u32::MAX));
    assert!(!hold_sched_for_fault(u32::MAX));
}

#[test]
fn independent_tables_preserve_active_holds_and_reclaim_hbm_debt() {
    let hbm = nv_rs_core::rmapi::client::MAX_GPUS as u32;
    let sched = 2 * hbm;
    for id in 0..sched {
        assert!(reserve_fault_sched_slot(id) && !has_hbm_instability_slot(id));
    }
    assert!(!hold_sched_for_fault(sched) && !has_hbm_instability_slot(sched));
    for id in 0..hbm {
        assert!(reserve_hbm_instability_slot(id));
    }
    reset_hbm_instability_slot(sched - 1);
    for id in [hbm, sched] {
        assert!(!hold_sched_for_fault(id) && !sched_fault_held(id));
    }
    assert!(reserve_fault_sched_slot(sched - 1) && !reserve_fault_sched_slot(sched));

    assert!(hold_sched_for_fault(0));
    reset_hbm_instability_slot(0);
    assert!(!reserve_fault_sched_slot(sched) && !reserve_hbm_instability_slot(hbm));
    assert_eq!((hbm_sched_held_mask(0), hbm_sched_held_mask(1)), (u32::MAX, 0));
    assert!(or_hbm_sched_pause_mask(0, 32) && clear_sched_fault_hold(0));
    reset_hbm_instability_slot(0);
    assert_eq!(hbm_sched_non_fault_held_mask(0), 32);
    assert!(reserve_fault_sched_slot(sched) && !reserve_hbm_instability_slot(hbm));
    set_hbm_sched_pause_mask(0, 0);
    for id in 0..=sched {
        reset_hbm_instability_slot(id);
    }
}
