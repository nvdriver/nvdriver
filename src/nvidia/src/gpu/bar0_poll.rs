//! Shared `no_std` BAR0/MMIO PRI-fault classification.
//!
//! Ported from upstream `gpu::bar0_poll` so the PRAMIN window helpers can tell a
//! lost/bus-fault readback from a real register value instead of acting on it.

/// Returns `true` for PCIe bus-loss (`0xffff_ffff`) or NVIDIA PRI error
/// (`0xbad0_0000..=0xbadf_ffff`) MMIO readbacks.
///
/// Matches the canonical PRI-fault mask used across `gpu::gr_golden` and
/// `gpu::hbm_clock`.
#[inline]
pub const fn is_pri_fault_word(v: u32) -> bool {
    v == u32::MAX || (v & 0xfff0_0000) == 0xbad0_0000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pri_fault_word_classifies_bus_loss_and_pri_error_family() {
        for fault in [
            u32::MAX,
            0xbad0_0000,
            0xbad0_ffff,
            0xbad1_2345,
            0xbadf_0000,
            0xbadf_1100,
            0xbadf_5040,
            0xbadf_ffff,
        ] {
            assert!(is_pri_fault_word(fault), "expected fault for {fault:#010x}");
        }

        for valid in [
            0x0000_0000,
            0x0000_0001,
            0xbacf_ffff,
            0xbae0_0000,
            0xdead_beef,
            0xffff_fffe,
        ] {
            assert!(
                !is_pri_fault_word(valid),
                "expected non-fault for {valid:#010x}"
            );
        }
    }
}
