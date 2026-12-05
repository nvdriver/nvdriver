//! Stock V/F change sequence and the class-5 curve pick.
//!
//! The stock driver does not extrapolate NDIV; it reads the class-5 curve the
//! PMU publishes and picks the **first point whose frequency reaches the
//! target** (`#353` field report, corroborated by the read-only super-surface
//! capture of 2026-12-04).
//!
//! A voltage change is five commands (`#245-#259` in the trace):
//!
//! 1. CLK `0x0a` controller off (`03` at `+0x10`, `04` at `+0x1c`).
//! 2. VOLT func 5 sanity (target at `+0x1c`, floor at `+0x20`).
//! 3. CLK `0x0b` (four NAFLL domains plus the rail) - `_nv020896rm`, `0xd8`.
//! 4. VOLT func 2 SET (target at `+0x1c`).
//! 5. CLK `0x0a` controller on (`02` at `+0x14`).
//!
//! For a **lower** clock the SET comes before the CLK `0x0b`; for a raise it
//! comes after.

use crate::gpu::pmu_therm_clk;

/// Class-5 copy-out super-surface offset (`0xb8c50`).
pub const CLASS5_COPY_OFFSET: u32 = 0xb8c50;
/// The copy-out header is `0x110` bytes.
pub const CLASS5_HEADER_BYTES: usize = 0x110;
/// Each curve entry is `0xa0` bytes.
pub const CLASS5_ENTRY_BYTES: usize = 0xa0;
/// The stock curve has 132 entries.
pub const CLASS5_ENTRIES: usize = 132;

/// One class-5 curve entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CurvePoint {
    /// 2 = fixed domain, 3 = NAFLL grid point.
    pub kind: u8,
    pub mhz: u32,
    pub uv: u32,
}

/// The class-5 curve, in table order.
#[derive(Clone, Copy, Debug)]
pub struct Class5Curve {
    points: [CurvePoint; CLASS5_ENTRIES],
    len: usize,
}

impl Class5Curve {
    pub const fn empty() -> Self {
        Self {
            points: [CurvePoint {
                kind: 0,
                mhz: 0,
                uv: 0,
            }; CLASS5_ENTRIES],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn points(&self) -> &[CurvePoint] {
        &self.points[..self.len]
    }

    /// The stock pick: the first entry (table order) whose frequency reaches
    /// `target_mhz`. This is the lowest voltage that covers the target, not
    /// the nearest frequency.
    pub fn pick(&self, target_mhz: u32) -> Option<(usize, CurvePoint)> {
        self.points()
            .iter()
            .copied()
            .enumerate()
            .find(|(_, point)| point.kind != 2 && point.mhz >= target_mhz)
    }

    /// The fixed-domain point for an exact frequency (type 2).
    pub fn fixed(&self, mhz: u32) -> Option<CurvePoint> {
        self.points()
            .iter()
            .copied()
            .find(|point| point.kind == 2 && point.mhz == mhz)
    }
}

/// Decode one `0xa0`-byte class-5 entry: `kind` at `+0`, frequency MHz at
/// `+0x0c`, voltage uV at `+0x10` (super-surface capture, 2026-12-04).
pub fn decode_curve_entry(entry: &[u8]) -> Option<CurvePoint> {
    if entry.len() < 0x14 {
        return None;
    }
    let rd32 = |off: usize| -> u32 {
        u32::from_le_bytes([entry[off], entry[off + 1], entry[off + 2], entry[off + 3]])
    };
    Some(CurvePoint {
        kind: entry[0],
        mhz: rd32(0x0c),
        uv: rd32(0x10),
    })
}

/// Parse the class-5 copy-out region. `buf` starts at the group header.
pub fn parse_class5(buf: &[u8]) -> Option<Class5Curve> {
    if buf.len() < CLASS5_HEADER_BYTES || buf[2] != 5 {
        return None;
    }
    let count = u16::from_le_bytes([*buf.get(4)?, *buf.get(5)?]) as usize;
    let count = count.min(CLASS5_ENTRIES);
    let need = CLASS5_HEADER_BYTES.checked_add(count.checked_mul(CLASS5_ENTRY_BYTES)?)?;
    if buf.len() < need {
        return None;
    }
    let mut curve = Class5Curve::empty();
    for (index, point) in curve.points.iter_mut().enumerate().take(count) {
        let at = CLASS5_HEADER_BYTES + index * CLASS5_ENTRY_BYTES;
        *point = decode_curve_entry(&buf[at..at + CLASS5_ENTRY_BYTES])?;
    }
    curve.len = count;
    Some(curve)
}

/// The five steps of a stock voltage change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeStep {
    /// CLK `0x0a` controller off.
    ClkOff,
    /// VOLT func 5 sanity.
    VoltSanity,
    /// CLK `0x0b` NAFLL domains + rail.
    ClkDomains,
    /// VOLT func 2 SET.
    VoltSet,
    /// CLK `0x0a` controller on.
    ClkOn,
}

/// Largest change request (`CLK 0x0b`, `VOLT 5`, `VOLT 2` are `0xd8`).
pub const MAX_CHANGE_RPC: usize = 0xd8;

/// Build one change RPC into `out`. Returns the length, or `None` for a bad
/// entry count / short buffer.
pub fn build_step(
    step: ChangeStep,
    client_id: u8,
    target_uv: u32,
    floor_uv: u32,
    clk_entries: &[pmu_therm_clk::Clk0bEntry],
    out: &mut [u8; MAX_CHANGE_RPC],
) -> Option<usize> {
    match step {
        ChangeStep::ClkOff => {
            let rpc: &mut [u8; pmu_therm_clk::RPC_SIZE_CLK_0A] = (&mut out
                [..pmu_therm_clk::RPC_SIZE_CLK_0A])
                .try_into()
                .ok()?;
            pmu_therm_clk::init_clk_0a_off_rpc(rpc);
            Some(rpc.len())
        }
        ChangeStep::VoltSanity => {
            let rpc: &mut [u8; crate::gpu::pmu_volt::RPC_SIZE_VOLT_SANITY_CHECK] = (&mut out
                [..crate::gpu::pmu_volt::RPC_SIZE_VOLT_SANITY_CHECK])
                .try_into()
                .ok()?;
            crate::gpu::pmu_volt::init_volt_sanity_rpc_floor(rpc, client_id, target_uv, floor_uv);
            Some(rpc.len())
        }
        ChangeStep::ClkDomains => {
            let rpc: &mut [u8; pmu_therm_clk::RPC_SIZE_CLK_0B] = (&mut out
                [..pmu_therm_clk::RPC_SIZE_CLK_0B])
                .try_into()
                .ok()?;
            pmu_therm_clk::init_clk_0b_rpc_rail(rpc, clk_entries, target_uv, floor_uv)?;
            Some(rpc.len())
        }
        ChangeStep::VoltSet => {
            let rpc: &mut [u8; crate::gpu::pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE] = (&mut out
                [..crate::gpu::pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE])
                .try_into()
                .ok()?;
            crate::gpu::pmu_volt::init_volt_set_voltage_rpc_floor(
                rpc, client_id, 0, target_uv, floor_uv,
            );
            Some(rpc.len())
        }
        ChangeStep::ClkOn => {
            let rpc: &mut [u8; pmu_therm_clk::RPC_SIZE_CLK_0A] = (&mut out
                [..pmu_therm_clk::RPC_SIZE_CLK_0A])
                .try_into()
                .ok()?;
            pmu_therm_clk::init_clk_0a_on_rpc(rpc);
            Some(rpc.len())
        }
    }
}

/// Stock order: raising puts the NAFLL update before the SET; lowering puts
/// the SET first.
pub const fn change_steps(lower: bool) -> [ChangeStep; 5] {
    if lower {
        [
            ChangeStep::ClkOff,
            ChangeStep::VoltSanity,
            ChangeStep::VoltSet,
            ChangeStep::ClkDomains,
            ChangeStep::ClkOn,
        ]
    } else {
        [
            ChangeStep::ClkOff,
            ChangeStep::VoltSanity,
            ChangeStep::ClkDomains,
            ChangeStep::VoltSet,
            ChangeStep::ClkOn,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve_with(
        entries: &[(u8, u32, u32)],
    ) -> [u8; CLASS5_HEADER_BYTES + 6 * CLASS5_ENTRY_BYTES] {
        const LEN: usize = CLASS5_HEADER_BYTES + 6 * CLASS5_ENTRY_BYTES;
        let mut buf = [0u8; LEN];
        buf[0] = 5;
        buf[1] = 0xff;
        buf[2] = 5;
        buf[4..6].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        for (i, &(kind, mhz, uv)) in entries.iter().enumerate() {
            let at = CLASS5_HEADER_BYTES + i * CLASS5_ENTRY_BYTES;
            buf[at] = kind;
            buf[at + 0x0c..at + 0x10].copy_from_slice(&mhz.to_le_bytes());
            buf[at + 0x10..at + 0x14].copy_from_slice(&uv.to_le_bytes());
        }
        buf
    }

    #[test]
    fn pick_is_the_first_point_reaching_the_target() {
        let buf = curve_with(&[
            (3, 405, 450_000),
            (3, 1387, 775_000),
            (3, 1387, 781_250),
            (3, 1537, 843_750),
            (2, 877, 700_000),
        ]);
        let curve = parse_class5(&buf).unwrap();
        assert_eq!(curve.len(), 5);
        assert_eq!(
            curve.pick(1380),
            Some((
                1,
                CurvePoint {
                    kind: 3,
                    mhz: 1387,
                    uv: 775_000
                }
            ))
        );
        assert_eq!(
            curve.pick(1388),
            Some((
                3,
                CurvePoint {
                    kind: 3,
                    mhz: 1537,
                    uv: 843_750
                }
            ))
        );
        assert_eq!(curve.pick(2000), None);
        assert_eq!(
            curve.fixed(877),
            Some(CurvePoint {
                kind: 2,
                mhz: 877,
                uv: 700_000
            })
        );
    }

    #[test]
    fn parse_rejects_a_truncated_region() {
        let buf = curve_with(&[(3, 405, 450_000)]);
        assert!(parse_class5(&buf[..CLASS5_HEADER_BYTES + 4]).is_none());
        let mut wrong = buf;
        wrong[2] = 4;
        assert!(parse_class5(&wrong).is_none());
    }

    #[test]
    fn curve_entry_decodes_one_entry_and_refuses_short_slices() {
        let mut entry = [0u8; CLASS5_ENTRY_BYTES];
        entry[0] = 3;
        entry[0x0c..0x10].copy_from_slice(&1387u32.to_le_bytes());
        entry[0x10..0x14].copy_from_slice(&775_000u32.to_le_bytes());
        assert_eq!(
            decode_curve_entry(&entry),
            Some(CurvePoint {
                kind: 3,
                mhz: 1387,
                uv: 775_000,
            })
        );
        assert!(decode_curve_entry(&entry[..0x13]).is_none());
        let mut fixed = entry;
        fixed[0] = 2;
        assert_eq!(decode_curve_entry(&fixed).map(|p| p.kind), Some(2));
    }

    #[test]
    fn change_order_matches_the_stock_rule() {
        assert_eq!(
            change_steps(false),
            [
                ChangeStep::ClkOff,
                ChangeStep::VoltSanity,
                ChangeStep::ClkDomains,
                ChangeStep::VoltSet,
                ChangeStep::ClkOn,
            ]
        );
        assert_eq!(
            change_steps(true),
            [
                ChangeStep::ClkOff,
                ChangeStep::VoltSanity,
                ChangeStep::VoltSet,
                ChangeStep::ClkDomains,
                ChangeStep::ClkOn,
            ]
        );
    }

    #[test]
    fn change_steps_build_the_five_requests() {
        let entries = [pmu_therm_clk::Clk0bEntry { a: 1, b: 2, c: 3 }; 4];
        let mut buf = [0u8; MAX_CHANGE_RPC];
        let mut lens = [0usize; 5];
        for (index, step) in change_steps(false).iter().enumerate() {
            lens[index] = build_step(*step, 0, 781_250, 656_250, &entries, &mut buf).unwrap();
            let unit = match step {
                ChangeStep::ClkOff | ChangeStep::ClkOn | ChangeStep::ClkDomains => {
                    pmu_therm_clk::UNIT_CLK
                }
                ChangeStep::VoltSanity | ChangeStep::VoltSet => crate::gpu::pmu_volt::UNIT_VOLT,
            };
            assert_eq!(buf[1], unit, "step {step:?}");
        }
        assert_eq!(lens, [0x20, 0xd8, 0xd8, 0xd8, 0x20]);
        let too_many = [pmu_therm_clk::Clk0bEntry { a: 0, b: 0, c: 0 }; 12];
        assert!(build_step(
            ChangeStep::ClkDomains,
            0,
            781_250,
            656_250,
            &too_many,
            &mut buf
        )
        .is_none());
    }

    #[test]
    fn change_requests_carry_the_live_floor_and_clk_tail() {
        let entries = [
            pmu_therm_clk::Clk0bEntry {
                a: 1,
                b: 1_237_000,
                c: 0,
            },
            pmu_therm_clk::Clk0bEntry {
                a: 2,
                b: 1_125_000,
                c: 0,
            },
            pmu_therm_clk::Clk0bEntry {
                a: 4,
                b: 1_102_000,
                c: 0,
            },
            pmu_therm_clk::Clk0bEntry {
                a: 0x0010_0000,
                b: 1_065_000,
                c: 0,
            },
        ];
        let mut buf = [0u8; MAX_CHANGE_RPC];
        let set_len =
            build_step(ChangeStep::VoltSet, 1, 737_500, 693_750, &entries, &mut buf).unwrap();
        assert_eq!(set_len, 0xd8);
        assert_eq!(
            u32::from_le_bytes(buf[0x1c..0x20].try_into().unwrap()),
            737_500
        );
        assert_eq!(
            u32::from_le_bytes(buf[0x20..0x24].try_into().unwrap()),
            693_750
        );
        for index in 1..8 {
            let at = 0x18 + index * 0x18;
            assert_eq!(
                u32::from_le_bytes(buf[at..at + 4].try_into().unwrap()),
                0xffff_ffff
            );
        }
        let clk_len = build_step(
            ChangeStep::ClkDomains,
            1,
            737_500,
            693_750,
            &entries,
            &mut buf,
        )
        .unwrap();
        assert_eq!(clk_len, 0xd8);
        assert_eq!(
            u32::from_le_bytes(buf[0xac..0xb0].try_into().unwrap()),
            737_500
        );
        assert_eq!(
            u32::from_le_bytes(buf[0xb0..0xb4].try_into().unwrap()),
            693_750
        );
    }

    #[test]
    fn set_path_never_posts_a_bare_set() {
        // Raising puts the clock gate and the domain change before the SET.
        assert_eq!(
            change_steps(false)[..4],
            [
                ChangeStep::ClkOff,
                ChangeStep::VoltSanity,
                ChangeStep::ClkDomains,
                ChangeStep::VoltSet,
            ]
        );
        let mut buf = [0u8; MAX_CHANGE_RPC];
        // An unsourced CLK 0x0b cannot be built, so the caller must stop
        // before sending the SET alone (W2 halt at PC15 0x2455c).
        assert!(build_step(ChangeStep::ClkDomains, 1, 781_250, 718_750, &[], &mut buf).is_none());
        // The gate is ordering, not the SET RPC itself.
        assert!(build_step(ChangeStep::VoltSet, 1, 781_250, 718_750, &[], &mut buf).is_some());
    }
}
