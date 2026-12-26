//! GP107 PMU frequency-locked loop descriptors from BIT C v2.

use super::{
    gp107_clock_domains::ClockDomains, gp107_voltage, pmu_pmgr::write_boardobjgrp_e32_header,
    rom_bit,
};
use crate::le;
use nv_rs_abi::NvStatus;

const HEADER_BYTES: usize = 0x30;
const RECORD_BYTES: usize = 0x40;
pub const GROUP_BYTES: usize = HEADER_BYTES + 32 * RECORD_BYTES;
// GP107 _nv020616rm initializes a 450 mV LUT and uses the chip's 10 mV step.
pub const LUT_MIN_UV: u32 = 450_000;
pub const LUT_STEP_UV: u32 = 10_000;
pub const LUT_POINTS: u8 = (800_000 / LUT_STEP_UV) as u8;
const MAX_COEFFICIENT: u16 = 0x1ff;

/// FUSE_STATUS_OPT_GPC: one bit per physical GPC, set when it is fused off.
pub const GPC_DISABLE_FUSE: u32 = 0x2_1c1c;
/// GP107 has two physical GPCs.
pub const GPC_MASK: u32 = 0b11;

/// FLL controller ids of physical GPC0..GPC5.
pub const GPC_CONTROLLERS: core::ops::RangeInclusive<u8> = 3..=8;

/// Whether the controller exists on this board. Controllers 3..=8 belong to
/// physical GPC0..GPC5 (GP107 exposes 3 and 4, GP102 all six); a fused-off GPC
/// answers reads with a PRI error. A GP104 has four GPCs and its fuse word also sets the
/// bits of the two it lacks (GTX 1070 with GPC2 fused off: `0x34`).
pub const fn controller_present(id: u8, disabled_gpcs: u32) -> bool {
    match id {
        3..=8 => disabled_gpcs & (1 << (id - 3)) == 0,
        _ => true,
    }
}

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

/// FLL request-word mode field (`[3:2]`): 1 and 3 are the valid request modes.
const REQUEST_MODE_SHIFT: u32 = 2;
const REQUEST_MODE_MASK: u32 = 0x3 << REQUEST_MODE_SHIFT;
/// FLL request-word coefficient field (`[12:4]`), the ndiv value the frequency is
/// decoded from.
const REQUEST_COEFFICIENT_MASK: u32 = 0x1ff << 4;

/// Whether word `index` of the pre-PMU clock snapshot reads back at the same
/// clock state at teardown. Layout: 0-1 VID period and duty, then one
/// `(control & lock-enable, request)` pair per FLL controller.
///
/// VID and control words are compared exactly. A request word is compared by
/// its coefficient field and a valid mode: the firmware owns bit 0 (set on a
/// GP102 while the board-object groups load, `#483`), and the remaining
/// out-of-field bits are status/encoding bits that differ between the boot P8
/// bypass encoding (`0x3020_00bd`) and the P0/P5 FLL encoding (`0x1020_0xxx`)
/// observed on stock 580.95.05 for the same controller. Both modes 1 and 3 are
/// accepted by `BoardGroups::read_fll_requests` (`src/nvidia/kernel/gp107_pmu.rs`), so requiring the
/// raw mode/high bits to equal the pre-PMU snapshot failed teardown on a
/// firmware-normalized but frequency-identical restore.
pub fn clock_snapshot_word_matches(index: usize, observed: u32, baseline: u32) -> bool {
    if observed == baseline {
        return true;
    }
    if index < 2 || index.is_multiple_of(2) {
        return false;
    }
    let coefficient = observed & REQUEST_COEFFICIENT_MASK;
    let mode = (observed & REQUEST_MODE_MASK) >> REQUEST_MODE_SHIFT;
    coefficient != 0
        && coefficient == (baseline & REQUEST_COEFFICIENT_MASK)
        && matches!(mode, 1 | 3)
}
pub fn frequency_scale(
    group: &[u8],
    domain: u32,
    controller: Option<u8>,
) -> Result<FllScale, NvStatus> {
    if group.len() != GROUP_BYTES || !le::idx::eq(&group[..3], &[1, 1, 4]) {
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
    if out.len() != GROUP_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let bit = rom_bit::locate(rom, 0).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    if bit.status != NvStatus::OK {
        return Err(bit.status);
    }
    let clock = gp107_voltage::token_v2(rom, bit.offset, rom_bit::BitTokenId::Clock)?;
    let (header, records, stride) = gp107_voltage::table_v10(rom, clock, 0x10, 6, 15)?;
    if header.len() != 6 || stride != 15 || !le::idx::eq(&header[4..6], &[0, 0]) {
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
        // _nv000238rm reads entry bytes 7..9 as a u16 fll_params and uses
        // only MDIV (bits 0..4) and SKIP_PLDIV_BELOW_DVCO_MIN (bit 5).
        let fll_params = u16::from_le_bytes([record[7], record[8]]);
        let mdiv = (fll_params & 0x1f) as u8;
        let skip_pldiv_below_dvco_min = ((fll_params >> 5) & 1) as u8;
        if record[0] != 1
            || record[5] == u8::MAX
            || record[6] == u8::MAX
            || mdiv == 0
            || le::idx::eq(&record[11..13], &[0, 0])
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
        row[5] = mdiv;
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
        row[0x23] = skip_pldiv_below_dvco_min;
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
    fn only_controllers_of_fused_off_gpcs_are_absent() {
        // (OPT_GPC fuse, absent controller IDs). 0b01 is a Quadro P400.
        // GP102 has six physical GPCs mapped to controllers 3..=8.
        for (fuse, absent) in [
            (0b00, &[][..]),
            (0b01, &[3][..]),
            (0b10, &[4][..]),
            (1 << 5, &[8][..]),
            (0b0010_0011, &[3, 4, 8][..]),
        ] {
            for id in [3, 4, 5, 6, 7, 8, 2, 0] {
                assert_eq!(
                    controller_present(id, fuse),
                    !absent.contains(&id),
                    "{fuse:#b} {id}"
                );
            }
        }
    }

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

    fn make_fll_rom(headers: [u8; 6], entries: &[[u8; 15]]) -> std::vec::Vec<u8> {
        let mut rom = std::vec![0u8; 0x600];
        let bit = 0x20usize;
        let hdr = &mut rom[bit..bit + 12];
        hdr.copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 1, 0]);
        hdr[11] = 0u8.wrapping_sub(hdr.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)));
        rom[bit + 12..bit + 18].copy_from_slice(&[b'C', 2, 0x14, 0, 0x50, 0]);
        rom[0x58..0x5c].copy_from_slice(&0x80u32.to_le_bytes());
        rom[0x60..0x64].copy_from_slice(&0x120u32.to_le_bytes());

        rom[0x80..0x87].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xe8, 0x03]);
        for (record, (usage, first, last, master)) in
            rom[0x87..0xd8].as_chunks_mut::<9>().0.iter_mut().zip([
                (1u8, 0u8, 0u8, 0u8),
                (2, 1, 1, 0),
                (1, 3, 3, 0),
                (2, 2, 2, 0),
                (2, 4, 4, 7),
                (0, 0, 0, 0),
                (0, 0, 0, 0),
                (1, 5, 5, 0),
                (2, 4, 4, 2),
            ])
        {
            record[0] = usage;
            record[1] = first;
            record[2] = last;
            record[3] = master;
        }

        rom[0x120..0x126].copy_from_slice(&headers);
        for (idx, entry) in entries.iter().enumerate() {
            let off = 0x126 + idx * 15;
            rom[off..off + 15].copy_from_slice(entry);
        }
        rom
    }

    fn fll_entry(fll_params: [u8; 2]) -> [u8; 15] {
        [
            0x01,
            0x00,
            0x03,
            0x29,
            0x00,
            0x00,
            0x04,
            fll_params[0],
            fll_params[1],
            0x07,
            0x00,
            0x95,
            0x01,
            0x2a,
            0x03,
        ]
    }

    #[test]
    fn fll_params_high_byte_is_reserved_and_does_not_change_the_payload() {
        let header = [0x10, 0x06, 0x0f, 0x01, 0x00, 0x00];
        let zero_high = make_fll_rom(header, &[fll_entry([0xf0, 0x00])]);
        let ff_high = make_fll_rom(header, &[fll_entry([0xf0, 0xff])]);
        let domains = ClockDomains::from_rom(&ff_high).unwrap();
        let mut expected = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&zero_high, &domains, &mut expected), Ok(()));
        let mut actual = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&ff_high, &domains, &mut actual), Ok(()));
        assert_eq!(actual, expected);

        let row = &actual[HEADER_BYTES..HEADER_BYTES + RECORD_BYTES];
        assert_eq!(row[0], 1);
        assert_eq!(row[4], 3);
        assert_eq!(row[5], 0x10);
        assert_eq!(row[6], 0);
        assert_eq!(row[7], 4);
        assert_eq!(&row[0x0a..0x0c], &[0x95, 0x01]);
        assert_eq!(
            u32::from_le_bytes([row[0x10], row[0x11], row[0x12], row[0x13]]),
            0x1000
        );
        assert_eq!(row[0x14], 1);
        assert_eq!(row[0x16], 10);
        assert_eq!(&row[0x1e..0x20], &[0x2a, 0x03]);
        assert_eq!(row[0x20], 7);
        assert_eq!(row[0x22], 0);
        assert_eq!(row[0x23], 1);
        assert_eq!(row[0x24], 1);
        assert_eq!(
            u32::from_le_bytes([actual[0x20], actual[0x21], actual[0x22], actual[0x23]]),
            1
        );
    }

    #[test]
    fn fll_params_zero_mdiv_is_rejected_with_any_high_byte() {
        let header = [0x10, 0x06, 0x0f, 0x01, 0x00, 0x00];
        for high in [0x00, 0xff] {
            let rom = make_fll_rom(header, &[fll_entry([0xe0, high])]);
            let domains = ClockDomains::from_rom(&rom).unwrap();
            let mut out = [0u8; GROUP_BYTES];
            assert_eq!(
                serialize_group(&rom, &domains, &mut out),
                Err(NvStatus::NOT_SUPPORTED)
            );
        }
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
    fn clock_snapshot_accepts_firmware_and_encoding_request_bits() {
        let baseline = ftw3_baseline();
        let mut observed = baseline;
        for request in observed[2..].iter_mut().skip(1).step_by(2) {
            // FTW3 bit 0 plus a stock-observed P0/P5 encoding of the same
            // coefficient: bit 29 cleared and mode 3 -> 1.
            *request = 0x1020_0305;
        }
        assert!(snapshot_matches(&observed, &baseline));
        // A later session's baseline may carry the firmware bit instead.
        assert!(snapshot_matches(&baseline, &observed));
    }

    #[test]
    fn clock_snapshot_fails_closed_on_control_vid_and_coefficient_changes() {
        let baseline = ftw3_baseline();
        for index in 0..18usize {
            let request_word = index >= 2 && !index.is_multiple_of(2);
            for bit in 0..32 {
                let mut observed = baseline;
                observed[index] ^= 1 << bit;
                let coefficient_changed = (REQUEST_COEFFICIENT_MASK & (1 << bit)) != 0;
                let expected = if !request_word || coefficient_changed {
                    false
                } else if (REQUEST_MODE_MASK & (1 << bit)) != 0 {
                    // 3 ^ 1 == 2 (invalid), 3 ^ 2 == 1 (valid).
                    (observed[index] & REQUEST_MODE_MASK) >> REQUEST_MODE_SHIFT == 1
                } else {
                    true
                };
                assert_eq!(
                    snapshot_matches(&observed, &baseline),
                    expected,
                    "word {index} bit {bit}"
                );
            }
        }
    }

    #[test]
    fn clock_snapshot_rejects_an_uninitialized_request_or_invalid_mode() {
        let mut baseline = ftw3_baseline();
        for request in baseline[2..].iter_mut().skip(1).step_by(2) {
            *request = 0;
        }
        assert!(snapshot_matches(&baseline, &baseline));
        let mut observed = baseline;
        observed[3] = 0x0000_000c; // mode 3, zero coefficient
        assert!(!snapshot_matches(&observed, &baseline));
        let mut observed = baseline;
        observed[3] = 0x1020_0300; // valid coefficient, invalid mode 0
        assert!(!snapshot_matches(&observed, &baseline));
    }
}
