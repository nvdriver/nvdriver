#![allow(dead_code)] // The real slot also holds PFIFO state, which this fixture leaves clear.
use core::sync::atomic::{AtomicU32, Ordering};
use nv_rs_core::gpu::hbm_clock::HbmBackoffReason;

struct Gpus {
    live: Option<u32>,
}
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
    assert!(reserve_fault_sched_slot(0));
    assert!(!has_hbm_instability_slot(0));
    assert!(reserve_hbm_instability_slot(0) && has_hbm_instability_slot(0));
    signal_hbm_instability(0, HbmBackoffReason::EccDbe);
    assert_eq!(hbm_instability_epoch(0), 1);
    assert_eq!(hbm_instability_epoch(1), 0);
    for id in 1..HBM_INSTABILITY_SLOTS as u32 {
        assert!(reserve_hbm_instability_slot(id));
    }
    assert!(!reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));
    let mut node = Node {
        gpus: Gpus { live: Some(0) },
    };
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
    let next = HBM_INSTABILITY_SLOTS as u32;
    assert!(reserve_fault_sched_slot(next));
    assert!(!has_hbm_instability_slot(next));
    reset_hbm_instability_slot(next);
    assert!(!reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));

    set_hbm_clock_unknown(0, false);
    // SAFETY: the fixture owns the node and all test operations use one thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(&mut node, 0) };
    assert_eq!(hbm_instability_epoch(0), 0);
    assert!(reserve_fault_sched_slot(next));
    assert!(!has_hbm_instability_slot(next));
    assert!(!has_hbm_instability_slot(0));
    assert!(reserve_hbm_instability_slot(next));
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
fn separate_reservations_keep_both_kinds_of_debt() {
    let hbm_capacity = nv_rs_core::rmapi::client::MAX_GPUS as u32;
    let sched_capacity = 2 * hbm_capacity;
    for id in 0..sched_capacity {
        assert!(reserve_fault_sched_slot(id));
        assert!(!has_hbm_instability_slot(id));
    }
    assert!(!hold_sched_for_fault(sched_capacity));
    assert!(!sched_fault_held(sched_capacity));

    for id in 0..hbm_capacity {
        assert!(reserve_hbm_instability_slot(id));
    }
    set_hbm_sched_guard_mask(0, 1 << 3);
    set_hbm_clock_unknown(1, true);
    set_hbm_sched_pause_mask(2, 1 << 4);
    assert!(!reserve_hbm_instability_slot(hbm_capacity));
    let spare = sched_capacity - 1;
    reset_hbm_instability_slot(spare);
    for gpu in [hbm_capacity, sched_capacity] {
        assert!(!hold_sched_for_fault(gpu) && !sched_fault_held(gpu));
    }
    assert!(reserve_fault_sched_slot(spare));
    assert!(!reserve_fault_sched_slot(sched_capacity));

    assert!(hold_sched_for_fault(0));
    reset_hbm_instability_slot(0);
    assert_eq!(hbm_sched_held_mask(0), u32::MAX);
    assert_eq!(hbm_sched_non_fault_held_mask(0), 1 << 3);
    assert!(reserve_fault_sched_slot(0));

    reset_hbm_instability_slot(1);
    assert!(reserve_fault_sched_slot(2));
    assert!(reserve_fault_sched_slot(sched_capacity));
    assert!(hbm_clock_unknown(1));
    reset_hbm_instability_slot(2);
    assert_eq!(hbm_sched_held_mask(2), 1 << 4);
    assert!(!reserve_hbm_instability_slot(hbm_capacity));
    assert!(clear_sched_fault_hold(0));
    assert_eq!(hbm_sched_held_mask(0), 1 << 3);
    assert!(hold_sched_for_fault(0));
    set_hbm_sched_guard_mask(0, 0);
    reset_hbm_instability_slot(0);
    assert!(has_hbm_instability_slot(0) && sched_fault_held(0));
    assert!(!reserve_hbm_instability_slot(hbm_capacity));
    assert!(or_hbm_sched_pause_mask(0, 1 << 5));
    assert!(clear_sched_fault_hold(0));
    reset_hbm_instability_slot(0);
    assert_eq!(hbm_sched_held_mask(0), 1 << 5);
    assert!(reserve_fault_sched_slot(sched_capacity + 1));

    set_hbm_sched_pause_mask(0, 0);
    reset_hbm_instability_slot(0);
    assert!(hold_sched_for_fault(hbm_capacity) && has_hbm_instability_slot(hbm_capacity));
    assert!(clear_sched_fault_hold(hbm_capacity));

    for id in 0..hbm_capacity {
        set_hbm_clock_unknown(id, false);
        set_hbm_sched_guard_mask(id, 0);
        set_hbm_sched_pause_mask(id, 0);
        reset_hbm_instability_slot(id);
    }
    for id in hbm_capacity..=sched_capacity + 1 {
        reset_hbm_instability_slot(id);
    }
}
