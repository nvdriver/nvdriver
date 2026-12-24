//! GP107 PMU frequency-locked loop descriptors from BIT C v2.

use super::{
    gp107_clock_domains::ClockDomains, gp107_voltage, pmu_pmgr::write_boardobjgrp_e32_header,
    rom_bit,
};
use nv_rs_abi::NvStatus;

const HEADER_BYTES: usize = 0x30;
const RECORD_BYTES: usize = 0x40;
pub const GROUP_BYTES: usize = HEADER_BYTES + 32 * RECORD_BYTES;
/// `NV_PTOP_SCAL_NUM_GPCS` (bits 4:0 = architectural GPC count, 6 on GP102).
pub const PTOP_NUM_GPCS_REG: u32 = 0x0002_2430;
/// `NV_FUSE_STATUS_OPT_GPC` (set bit `i` = physical GPC `i` floorswept).
pub const FUSE_OPT_GPC_REG: u32 = 0x0002_1c1c;
/// Default active GPC mask for GP107 (2 GPCs: GPC0..GPC1, FLL IDs 3..4).
pub const GP107_ALL_GPCS_MASK: u32 = 0x03;
/// Maximum GP10x physical GPC count represented by FLL controller IDs 3..=8.
pub const MAX_GP10X_GPCS: u32 = 6;
/// First GPC FLL/VIN controller ID (GPC0 = 3 .. GPC5 = 8).
pub const GPC_FLL_ID_BASE: u8 = 3;

/// Compute the active physical GPC bitmask from `NV_PTOP_SCAL_NUM_GPCS` (`0x22430`)
/// and `NV_FUSE_STATUS_OPT_GPC` (`0x21c1c`). Rejects PRI error / all-ones words with
/// `IO_ERROR` (`0xffff`) and zero/out-of-range masks with `NOT_SUPPORTED`.
pub fn active_gpc_mask_from_regs(ptop_num_gpcs: u32, fuse_opt_gpc: u32) -> Result<u32, NvStatus> {
    if super::gr_golden::is_pri_error(ptop_num_gpcs) || super::gr_golden::is_pri_error(fuse_opt_gpc)
    {
        return Err(NvStatus(0xffff));
    }
    let count = ptop_num_gpcs & 0x1f;
    if count == 0 || count > MAX_GP10X_GPCS {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let full = (1u32 << count) - 1;
    let active = full & !fuse_opt_gpc;
    if active == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok(active)
}

/// Whether Pascal FLL or VIN controller `id` belongs to an active physical GPC (or a
/// non-GPC domain such as SYS=0, XBAR=2, SRAM=10). GPC0..GPC5 map to IDs 3..=8.
pub const fn gpc_controller_active(id: u8, active_gpc_mask: u32) -> bool {
    if id >= GPC_FLL_ID_BASE && id < GPC_FLL_ID_BASE + MAX_GP10X_GPCS as u8 {
        let gpc = (id - GPC_FLL_ID_BASE) as u32;
        (active_gpc_mask & (1u32 << gpc)) != 0
    } else {
        true
    }
}
// GP107 _nv020616rm initializes a 450 mV LUT and uses the chip's 10 mV step.
pub const LUT_MIN_UV: u32 = 450_000;
pub const LUT_STEP_UV: u32 = 10_000;
pub const LUT_POINTS: u8 = (800_000 / LUT_STEP_UV) as u8;
const MAX_COEFFICIENT: u16 = 0x1ff;

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct FllScale {
    reference_mhz: u32,
    divisor: u32,
}

impl FllScale {
    pub fn coefficient_mhz(self, coefficient: u16) -> u32 {
        (u64::from(coefficient) * u64::from(self.reference_mhz) / u64::from(self.divisor)) as u32
    }

    /// Largest FLL output that does not exceed the requested whole MHz.
    pub fn round_down(self, target_mhz: u16) -> u32 {
        let divisor = u64::from(self.divisor);
        let reference = u64::from(self.reference_mhz);
        let limit = (u64::from(target_mhz) + 1) * divisor;
        // Truncating the quotient permits any numerator strictly below limit.
        let coefficient = ((limit - 1) / reference).min(u64::from(MAX_COEFFICIENT));
        self.coefficient_mhz(coefficient as u16)
    }
}

/// Bit 0 of a GP10x FLL request word (`+0x58`), outside the mode (`[3:2]`) and
/// coefficient (`[12:4]`) fields. On a GP102 (EVGA FTW3, `#483`) the PMU firmware
/// sets it in all eight controllers while the board-object groups load, with no
/// clock transition requested, and it stays set after the PMU is reset. No CPU
/// code in 580.178.04 `nv-kernel.o_binary` reads or writes the GP10x GPC request
/// words (`0x1e0258`...), and its only `0x136458`/`0x136e58` accesses are in the
/// GV100-layout functions that also address `0x132a58` (`_nv020630rm`..
/// `_nv020637rm`, `_nv060155rm`), so stock never restores it.
pub const REQUEST_FIRMWARE_BIT: u32 = 1;

/// Cold-boot DevInit leaves GP102 NAFLL request words in Fixed-Frequency Regime
/// (`mode = 3` at bits `[3:2]`, `bit 29 = 1`, e.g. `0x3020_030c` for `ndiv = 48`).
/// Once the PMU executes a `VF_SWITCH` and restores the exact same baseline `ndiv`,
/// it leaves the controller in Voltage Regime (`mode = 1`, `bit 29 = 0`,
/// `bit 0 = 1`, e.g. `0x1020_0305` — the same state stock leaves on unload).
/// Both bits must clear together at the same `ndiv`; flipping either bit alone or
/// changing any other field is still rejected.
const COLD_FFR_TO_VR_BITS: u32 = (1 << 29) | (1 << 3);

/// Whether word `index` of the pre-PMU clock snapshot reads back unchanged at
/// teardown. Layout: 0-1 VID period and duty, then one `(control & lock-enable,
/// request)` pair per FLL controller. Every bit is compared except
/// [`REQUEST_FIRMWARE_BIT`] of the request words and the one-way cold-DevInit
/// FFR (`mode = 3`, `bit 29 = 1`) to PMU VR (`mode = 1`, `bit 29 = 0`) regime
/// transition at the identical `ndiv`.
pub fn clock_snapshot_word_matches(index: usize, observed: u32, baseline: u32) -> bool {
    if index >= 2 && index % 2 == 1 {
        let diff = (observed ^ baseline) & !REQUEST_FIRMWARE_BIT;
        if diff == 0 {
            return true;
        }
        return diff == COLD_FFR_TO_VR_BITS
            && (baseline & COLD_FFR_TO_VR_BITS) == COLD_FFR_TO_VR_BITS
            && ((baseline >> 2) & 3) == 3
            && ((observed >> 2) & 3) == 1
            && (observed & COLD_FFR_TO_VR_BITS) == 0;
    }
    observed == baseline
}

const GP10X_LOWEST_NDIV: u32 = 8;

/// Decode a raw NAFLL request/status word (`+0x58`) into 1x clock kHz.
/// GP10x (`boot0_arch == 0x130 && boot0_impl != 0`) uses 405 MHz / 16 (2x)
/// -> 405 MHz / 32 per ndiv step (live GP102/GP107 VBIOS FLL tables;
/// `nvgpu@1ae0167 bios.h:96-114`); GP100/GV100 retain 7.5 MHz per step.
pub fn decode_nafll_khz(boot0: u32, raw_reg: u32) -> Option<u32> {
    if (raw_reg >> 20) == 0xbad || raw_reg == u32::MAX {
        return None;
    }
    let ndiv = (raw_reg >> 4) & 0x1ff;
    let boot_id = super::chip_arch::BootId::decode(boot0, 0);
    let gp10x = boot_id.boot0_arch == 0x130 && boot_id.boot0_impl != 0x0;
    let lowest = if gp10x { GP10X_LOWEST_NDIV } else { 40 };
    if !(lowest..=300).contains(&ndiv) {
        return None;
    }
    if gp10x {
        Some((ndiv * 405_000) / 32)
    } else {
        Some(ndiv * 7_500)
    }
}

/// Split one GPC NAFLL poll into the MHz published for this sample and the
/// last-known kHz kept for NVML-style consumers.
///
/// `sample_khz` is this poll's [`decode_nafll_khz`] result (`None` is no
/// sample). `cached_khz` is the previous last-known value.
///
/// Hwmon treats each nonzero GPC publication as a fresh sample, so a missing
/// sample publishes 0 and leaves the cache unchanged. A sample updates both:
/// the cache becomes that kHz and the published MHz is `kHz / 1000`.
pub fn nafll_gpc_publication(sample_khz: Option<u32>, cached_khz: u32) -> (u32, u32) {
    match sample_khz {
        Some(khz) => (khz / 1000, khz),
        None => (0, cached_khz),
    }
}

pub fn frequency_scale(
    group: &[u8],
    domain: u32,
    controller: Option<u8>,
) -> Result<FllScale, NvStatus> {
    if group.len() != GROUP_BYTES || group[..3] != [1, 1, 4] {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mut scale = None;
    for row in group[HEADER_BYTES..].as_chunks::<RECORD_BYTES>().0 {
        let mask = u32::from_le_bytes([row[0x10], row[0x11], row[0x12], row[0x13]]);
        if row[0] != 1 || mask != domain || controller.is_some_and(|id| row[4] != id) {
            continue;
        }
        // Falcon 0x216d7 populates the operands read by the FLL frequency
        // converters at 0x23811 and 0x238bb.
        let reference_mhz = u32::from(u16::from_le_bytes([row[0xa], row[0xb]]));
        let divisor = u32::from(row[5]) * u32::from(u16::from_le_bytes([row[0xc], row[0xd]]));
        if reference_mhz == 0 || divisor == 0 || row[0x25] != 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let value = FllScale {
            reference_mhz,
            divisor,
        };
        if scale.is_some_and(|other| other != value) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        scale = Some(value);
    }
    scale.ok_or(NvStatus::NOT_SUPPORTED)
}

fn write(out: &mut [u8], offset: usize, bytes: &[u8]) {
    for (target, source) in out[offset..offset + bytes.len()].iter_mut().zip(bytes) {
        *target = core::hint::black_box(*source);
    }
}

/// Serialize the Pascal FLL controller table. Two GPCs share their
/// LUT through the first matching controller in the domain.
pub fn serialize_group(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    serialize_group_for_gpcs(rom, domains, u32::MAX, out)
}

/// Serialize the Pascal FLL controller table, omitting floorswept GPC FLL
/// controllers (`id = 3..=8`) whose bit is clear in `active_gpc_mask`.
pub fn serialize_group_for_gpcs(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    active_gpc_mask: u32,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    if out.len() != GROUP_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let bit = rom_bit::locate(rom, 0).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    if bit.status != NvStatus::OK {
        return Err(bit.status);
    }
    let clock = gp107_voltage::token_v2(rom, bit.offset, rom_bit::BitTokenId::Clock)?;
    let (header, records, stride) = gp107_voltage::table_v10(rom, clock, 0x10, 6, 15)?;
    if header.len() != 6 || stride != 15 || header[4..6] != [0, 0] {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let zero = core::hint::black_box(0);
    for byte in out.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    let mut mask = 0u32;
    let mut masters = 0u32;
    let mut dvco_1x = 0u32;
    let mut controller_ids = 0u32;
    let mut domain_master = [u8::MAX; 32];
    let mut broadcast = [0u32; 32];
    for (index, record) in records.chunks_exact(stride).enumerate() {
        if record[0] == 0 {
            continue;
        }
        if !gpc_controller_active(record[2], active_gpc_mask) {
            continue;
        }
        if record[0] != 1
            || record[5] == u8::MAX
            || record[6] == u8::MAX
            || record[7] & 0x1f == 0
            || record[8] != 0
            || record[11..13] == [0, 0]
        {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let domain_index = record[1] & 0x1f;
        // These are the GP107 GPC2CLK, XBAR2CLK and SYS2CLK FLLs.
        if !matches!(domain_index, 0 | 1 | 3) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let domain = domains
            .domains()
            .find(|d| d.index == domain_index)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let id_bit = 1u32
            .checked_shl(u32::from(record[2]))
            .filter(|id| controller_ids & id == 0)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        controller_ids |= id_bit;
        let bit = 1 << index;
        mask |= bit;
        let master = &mut domain_master[usize::from(domain_index)];
        if *master == u8::MAX {
            *master = index as u8;
            masters |= bit;
        }
        broadcast[usize::from(*master)] |= bit;

        let base = HEADER_BYTES + index * RECORD_BYTES;
        let row = &mut out[base..base + RECORD_BYTES];
        row[0] = 1;
        row[4] = record[2];
        row[5] = record[7] & 0x1f;
        row[6] = record[5];
        row[7] = record[6];
        write(row, 0xa, &record[11..13]);
        row[0xc] = 1;
        write(row, 0x10, &domain.api_mask.to_le_bytes());
        row[0x14] = record[3] & 3;
        row[0x16] = (record[3] >> 2) & 0xf;
        row[0x1c] = 1; // Fixed-frequency regime until firmware activation.
        write(row, 0x1e, &record[13..15]);
        row[0x20] = record[9];
        row[0x22] = record[10];
        row[0x23] = (record[7] >> 5) & 1;
        row[0x24] = 1;
        dvco_1x |= u32::from(row[0x23]) << index;
    }
    if mask == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    for (index, attached) in broadcast.into_iter().enumerate() {
        if attached != 0 {
            write(
                out,
                HEADER_BYTES + index * RECORD_BYTES + 0x28,
                &attached.to_le_bytes(),
            );
        }
    }
    write_boardobjgrp_e32_header(out, 4, (32 - mask.leading_zeros()) as u8, mask);
    out[1] = 1;
    write(out, 0xc, &masters.to_le_bytes());
    write(out, 0x10, &LUT_STEP_UV.to_le_bytes());
    write(out, 0x14, &LUT_MIN_UV.to_le_bytes());
    out[0x18] = LUT_POINTS;
    write(out, 0x1c, &mask.to_le_bytes());
    write(out, 0x20, &dvco_1x.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn fll_round_down_respects_the_frequency_grid() {
        let scale = FllScale {
            reference_mhz: 405,
            divisor: 16,
        };
        assert_eq!(scale.round_down(6), 0);
        assert_eq!(scale.round_down(25), 25);
        assert_eq!(scale.round_down(50), 50);

        let scale = FllScale {
            reference_mhz: 20,
            divisor: 30,
        };
        // The first excluded coefficient (9) gives 6 MHz.
        assert_eq!(scale.round_down(5), 5);
    }

    #[test]
    fn fll_round_down_stays_within_the_readback_field() {
        let scale = FllScale {
            reference_mhz: 20,
            divisor: 10,
        };
        assert_eq!(scale.round_down(1020), 1020);
        assert_eq!(scale.round_down(1022), 1022);
        assert_eq!(scale.round_down(1024), 1022);
        assert_eq!(scale.round_down(u16::MAX), 1022);
    }

    #[test]
    #[ignore = "requires the board ROM and the NVIDIA FLL group"]
    fn gp107_fll_group_matches_stock() {
        let rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let captures =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let stock = std::fs::read(captures.join("group_0d_04_07ebc0.bin")).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut actual = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &mut actual), Ok(()));
        assert_eq!(actual.len(), stock.len());
        for (offset, (actual, stock)) in actual.into_iter().zip(stock).enumerate() {
            assert_eq!(actual, stock, "FLL at {offset:#x}");
        }
        for (mask, id, coefficient, mhz) in [
            (0x1000, 3, 96, 2430),
            (0x1000, 4, 96, 2430),
            (0x4000, 2, 94, 2379),
            (0x8000, 0, 86, 2176),
        ] {
            let scale = frequency_scale(&actual, mask, Some(id)).unwrap();
            assert_eq!(scale.coefficient_mhz(coefficient), mhz);
        }
    }

    fn snapshot_matches(observed: &[u32; 18], baseline: &[u32; 18]) -> bool {
        observed
            .iter()
            .zip(baseline)
            .enumerate()
            .all(|(index, (&observed, &baseline))| {
                clock_snapshot_word_matches(index, observed, baseline)
            })
    }

    /// The GP102 snapshot the FTW3 reported in #483: VID period/duty, then eight
    /// FLL `(control & 0x0001_0001, +0x58)` pairs.
    fn ftw3_baseline() -> [u32; 18] {
        let mut words = [0x0000_0001; 18];
        words[0] = 0x0000_00a0;
        words[1] = 0x0000_0043;
        for request in words[2..].iter_mut().skip(1).step_by(2) {
            *request = 0x3020_030c;
        }
        words
    }

    #[test]
    fn clock_snapshot_accepts_the_ftw3_firmware_request_bit() {
        let baseline = ftw3_baseline();
        let mut observed = baseline;
        for request in observed[2..].iter_mut().skip(1).step_by(2) {
            *request = 0x3020_030d;
        }
        assert!(snapshot_matches(&observed, &baseline));
        // The bit is not restored by stock, so a later session's baseline may carry it.
        assert!(snapshot_matches(&baseline, &observed));
    }

    #[test]
    fn clock_snapshot_accepts_cold_devinit_ffr_to_vr_regime_transition_at_same_ndiv() {
        let baseline = ftw3_baseline(); // 0x3020_030c (mode=3, bit29=1, ndiv=48)
        let mut observed = baseline;
        for request in observed[2..].iter_mut().skip(1).step_by(2) {
            *request = 0x1020_0305; // mode=1, bit29=0, bit0=1, same ndiv=48
        }
        assert!(snapshot_matches(&observed, &baseline));
        // Reverse transition (warm VR -> FFR) is rejected.
        assert!(!snapshot_matches(&baseline, &observed));
        // Changing ndiv during FFR -> VR transition is rejected.
        let mut wrong_ndiv = observed;
        wrong_ndiv[3] = 0x1020_0315;
        assert!(!snapshot_matches(&wrong_ndiv, &baseline));
        // VID duty change is still rejected even when FLL request words match.
        let mut wrong_vid = observed;
        wrong_vid[1] ^= 1;
        assert!(!snapshot_matches(&wrong_vid, &baseline));
    }

    #[test]
    fn clock_snapshot_fails_closed_on_every_other_bit() {
        let baseline = ftw3_baseline();
        for index in 0..18 {
            for bit in 0..32 {
                let mut observed = baseline;
                observed[index] ^= 1 << bit;
                let expected = index >= 2 && index % 2 == 1 && bit == 0;
                assert_eq!(
                    snapshot_matches(&observed, &baseline),
                    expected,
                    "word {index} bit {bit}"
                );
                if expected {
                    continue;
                }
                // The FTW3 firmware bit on every request word does not hide a real change.
                for request in observed[2..].iter_mut().skip(1).step_by(2) {
                    *request |= REQUEST_FIRMWARE_BIT;
                }
                assert!(
                    !snapshot_matches(&observed, &baseline),
                    "word {index} bit {bit} with bit 0 set"
                );
            }
        }
    }

    #[test]
    fn decode_nafll_khz_scales_gp10x_and_preserves_gp100_gv100() {
        let gp102_boot0 = 0x1320_00a1;
        let gp107_boot0 = 0x1370_00a1;
        let gp100_boot0 = 0x1300_00a1;
        let gv100_boot0 = 0x1400_00a1;

        assert_eq!(decode_nafll_khz(gp102_boot0, 48 << 4), Some(607_500));
        assert_eq!(decode_nafll_khz(gp102_boot0, 118 << 4), Some(1_493_437));
        assert_eq!(decode_nafll_khz(gp102_boot0, 125 << 4), Some(1_582_031));
        assert_eq!(decode_nafll_khz(gp107_boot0, 96 << 4), Some(1_215_000));
        assert_eq!(decode_nafll_khz(gp100_boot0, 100 << 4), Some(750_000));
        assert_eq!(decode_nafll_khz(gv100_boot0, 100 << 4), Some(750_000));

        assert_eq!(decode_nafll_khz(gp102_boot0, 11 << 4), Some(139_218));
        assert_eq!(decode_nafll_khz(gp102_boot0, 39 << 4), Some(493_593));
        assert_eq!(decode_nafll_khz(gp102_boot0, 7 << 4), None);
        assert_eq!(decode_nafll_khz(gp100_boot0, 39 << 4), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, 301 << 4), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, 0xbadf_1100), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, u32::MAX), None);
    }

    #[test]
    fn nafll_gpc_publication_publishes_this_poll_and_keeps_the_last_known_khz() {
        let boot0 = 0x1320_00a1;
        // GP100 architecture seed that `GpuFacts::live_gpc_khz` starts from.
        let cached = 1_189_500;

        let invalid = decode_nafll_khz(boot0, 0xbadf_1100);
        assert_eq!(invalid, None);
        assert_eq!(nafll_gpc_publication(invalid, cached), (0, cached));

        let valid = decode_nafll_khz(boot0, 48 << 4);
        assert_eq!(valid, Some(607_500));
        assert_eq!(nafll_gpc_publication(valid, cached), (607, 607_500));

        // A later dead poll must not republish the value the valid poll cached.
        assert_eq!(nafll_gpc_publication(None, 607_500), (0, 607_500));
    }

    #[test]
    fn active_gpc_mask_decodes_floorswept_gpcs_and_rejects_pri_errors() {
        // Full 6-GPC GP102 (ZOTAC P102-100 / GTX 1080 Ti).
        assert_eq!(active_gpc_mask_from_regs(6, 0x00), Ok(0x3f));
        // Floorswept GPC5 (FLL ID 8 disabled, e.g. P102-100 #1580 Comment #25).
        assert_eq!(active_gpc_mask_from_regs(6, 0x20), Ok(0x1f));
        assert!(gpc_controller_active(3, 0x1f));
        assert!(gpc_controller_active(7, 0x1f));
        assert!(!gpc_controller_active(8, 0x1f));
        // Non-GPC domains (SYS=0, XBAR=2, SRAM=10) remain active regardless of GPC mask.
        assert!(gpc_controller_active(0, 0x1f));
        assert!(gpc_controller_active(2, 0x1f));
        assert!(gpc_controller_active(10, 0x1f));
        // Floorswept GPC0 (FLL ID 3 disabled).
        assert_eq!(active_gpc_mask_from_regs(6, 0x01), Ok(0x3e));
        assert!(!gpc_controller_active(3, 0x3e));
        assert!(gpc_controller_active(4, 0x3e));
        // PRI errors and all-ones fail closed with IO_ERROR.
        assert_eq!(
            active_gpc_mask_from_regs(0xbadf_2025, 0),
            Err(NvStatus(0xffff))
        );
        assert_eq!(
            active_gpc_mask_from_regs(6, 0xbadf_2025),
            Err(NvStatus(0xffff))
        );
        assert_eq!(
            active_gpc_mask_from_regs(u32::MAX, 0),
            Err(NvStatus(0xffff))
        );
        // Zero active GPCs or out-of-range PTOP count fail closed.
        assert_eq!(
            active_gpc_mask_from_regs(6, 0x3f),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            active_gpc_mask_from_regs(0, 0),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            active_gpc_mask_from_regs(7, 0),
            Err(NvStatus::NOT_SUPPORTED)
        );
    }
}
