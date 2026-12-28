//! GV100 PERF request encoding: VFE_LOAD and the clock notice.

/// Encodes the 20-byte GV100 PERF VFE load or unload request. Stock 580.178.04
/// `_nv050799rm` submits unit 0x13, function 0x02 with `bLoad` at byte 0x10.
/// The FBQ transport supplies its own status preset.
pub const fn build_gv100_vfe_load_rpc(load: bool) -> [u8; 0x14] {
    let mut rpc = [0; 0x14];
    rpc[1] = 0x13;
    rpc[2] = 0x02;
    rpc[0x10] = load as u8;
    rpc
}

/// Match the startup LOAD before the transport fills in its header.
pub fn is_gv100_vfe_load(request: &[u8]) -> bool {
    crate::le::idx::eq(request, &build_gv100_vfe_load_rpc(true))
}

/// Synchronous PERF `0x13/0x0a` (`_nv015019rm` at `0x867270`) for ten GV100 clock domains.
pub fn build_gv100_clock_notice_rpc(level: u8, khz: &[u32; 10]) -> [u8; 0xd4] {
    let mut rpc = [0; 0xd4];
    (rpc[1], rpc[2], rpc[0x10]) = (0x13, 0x0a, level);
    for (i, &value) in khz.iter().enumerate() {
        crate::le::set::u32(&mut rpc, 0x14 + 12 * i, value);
    }
    rpc
}

#[cfg(test)]
mod tests {
    use super::build_gv100_vfe_load_rpc;

    #[test]
    fn gv100_clock_notice_matches_stock_binary_oracle() {
        let vector = include_str!("pmu_clock_notice_vectors.txt").trim();
        let oracle = crate::gpu::pmu_irq_service::tests::unhex(vector);
        let khz = core::array::from_fn(|i| crate::le::idx::u32(&oracle, 0x14 + 12 * i));
        let rpc = super::build_gv100_clock_notice_rpc(1, &khz);
        assert_eq!((oracle[0], rpc[0], &rpc[1..]), (3, 0, &oracle[1..]));
    }

    #[test]
    fn gv100_vfe_load_and_unload_match_stock_request_bytes() {
        // RM pre-submit header and the two archived GV100 payloads.
        assert_eq!(
            build_gv100_vfe_load_rpc(true),
            [0, 0x13, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]
        );
        assert_eq!(
            build_gv100_vfe_load_rpc(false),
            [0, 0x13, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }
}
