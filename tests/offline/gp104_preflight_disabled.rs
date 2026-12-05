//! Fixture boundary for host adapters that do not admit GP104 scratch reservations.

pub(crate) fn registered_range(state: u64) -> Option<nv_rs_core::mmu::vram::Range> {
    assert_eq!(state, 0, "this fixture has no GP104 scratch reservation owner");
    None
}
