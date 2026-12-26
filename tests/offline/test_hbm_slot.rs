#![allow(dead_code)] // The real slot also holds PFIFO state, which this fixture leaves clear.
use core::sync::atomic::{AtomicU32, Ordering};
use nv_rs_core::gpu::hbm_clock::HbmBackoffReason;

struct Gpus;
impl Gpus {
    fn facts(&self, _: u32) -> Option<()> {
        None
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
    // SAFETY: the fixture has no node and runs this path with one test thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(core::ptr::null_mut(), 0) };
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
}
