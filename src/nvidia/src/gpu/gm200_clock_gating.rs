//! Opt-in GM200 BLCG/SLCG and ELCG clock-gating helpers (#1750).
//!
//! - BLCG/SLCG tables come from [`super::clock_gating_gm200_tables`] (extracted from stock
//!   `580.178.04` in #1791).
//! - ELCG uses the shared Maxwell sequence in [`super::maxwell_elcg`]; only the numbering of the
//!   `gm200_elcg` module parameter is defined here ([`elcg_mode_from_param`]).
//!
//! Every mode is opt-in (default `0` = no register reads or writes).

use super::{
    bar0_poll::is_pri_fault_word,
    clock_gating_gm200_tables::{BLCG, SLCG},
    maxwell_elcg::{ElcgMode, ElcgSaved},
    registers::RegisterIo,
};

/// Active GM200 engine/subsystem clock-gating table IDs (15 tables).
pub const ACTIVE_CG_TABLES: &[u32] = &[
    0x1000, 0x2000, 0x2_0000, 0x10_0000, 0x10_4000, 0x10_5000, 0x10_6000, 0x10_a000, 0x10_f000,
    0x13_b000, 0x14_0000, 0x40_0000, 0x40_0001, 0x40_0002, 0x40_0003,
];

/// All 19 powered GM200 clock-gating table IDs (adds XVE `0x0`, `0x8b000`, `0x10c000`,
/// and PLTCG `0x120000` on top of [`ACTIVE_CG_TABLES`]).
pub const ALL_POWERED_CG_TABLES: &[u32] = &[
    0x0, 0x1000, 0x2000, 0x2_0000, 0x8_b000, 0x10_0000, 0x10_4000, 0x10_5000, 0x10_6000, 0x10_a000,
    0x10_c000, 0x10_f000, 0x12_0000, 0x13_b000, 0x14_0000, 0x40_0000, 0x40_0001, 0x40_0002,
    0x40_0003,
];

/// Upper bound on saved registers of one kind across [`ALL_POWERED_CG_TABLES`] (83 BLCG rows,
/// 79 SLCG rows).
pub const CG_MAX_SAVED: usize = 96;

/// Opt-in BLCG/SLCG mode selected by module parameter `gm200_cg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgMode {
    Off = 0,
    ActiveBoth = 1,
    ActiveBlcg = 2,
    ActiveSlcg = 3,
    AllPoweredBoth = 4,
}

impl CgMode {
    pub const fn from_param(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Off),
            1 => Some(Self::ActiveBoth),
            2 => Some(Self::ActiveBlcg),
            3 => Some(Self::ActiveSlcg),
            4 => Some(Self::AllPoweredBoth),
            _ => None,
        }
    }

    pub const fn do_blcg(self) -> bool {
        matches!(
            self,
            Self::ActiveBoth | Self::ActiveBlcg | Self::AllPoweredBoth
        )
    }

    pub const fn do_slcg(self) -> bool {
        matches!(
            self,
            Self::ActiveBoth | Self::ActiveSlcg | Self::AllPoweredBoth
        )
    }

    pub const fn tables(self) -> &'static [u32] {
        match self {
            Self::Off => &[],
            Self::AllPoweredBoth => ALL_POWERED_CG_TABLES,
            Self::ActiveBoth | Self::ActiveBlcg | Self::ActiveSlcg => ACTIVE_CG_TABLES,
        }
    }
}

/// Decodes module parameter `gm200_elcg`. Mode 2 is a no-op. Mode 4 enables a fixed list of
/// leading slots (stock divergence SD-2886: stock derives the active engine slots from
/// `NV_PTOP_DEVICE_INFO` `0x22700` bits 29:26).
pub const fn elcg_mode_from_param(v: u32) -> Option<ElcgMode> {
    match v {
        0 | 2 => Some(ElcgMode::Off),
        1 => Some(ElcgMode::EnableAll),
        3 => Some(ElcgMode::InitOnly),
        4 => Some(ElcgMode::StockFirstEight),
        _ => None,
    }
}

/// `(register, teardown value)` of every successful write, in write order.
#[derive(Debug, Clone, Copy)]
pub struct SavedRegs {
    pub count: usize,
    pub entries: [(u32, u32); CG_MAX_SAVED],
}

impl SavedRegs {
    pub const fn zeroed() -> Self {
        Self {
            count: 0,
            entries: [(0, 0); CG_MAX_SAVED],
        }
    }

    /// Writes `value` and records `teardown` only if the write succeeded. A full list writes
    /// nothing, so no register changes without a record.
    fn write<I: RegisterIo>(&mut self, io: &mut I, reg: u32, value: u32, teardown: u32) {
        if self.count < CG_MAX_SAVED && io.write32(reg, value).is_ok() {
            self.entries[self.count] = (reg, teardown);
            self.count += 1;
        }
    }

    /// Writes the teardown values in reverse order and goes on after a failure. Returns
    /// `(writes, failed)`. Verify saved BLCG originals. The SLCG table supplies write
    /// values but no readback masks, so a full comparison could pin the module indefinitely.
    fn restore<I: RegisterIo>(&self, io: &mut I, verify: bool) -> (u32, bool) {
        let mut writes = 0u32;
        let mut failed = false;
        for &(reg, value) in self.entries.iter().take(self.count).rev() {
            if io.write32(reg, value).is_ok() {
                writes += 1;
                if verify && !matches!(io.read32(reg), Ok(actual) if actual == value) {
                    failed = true;
                }
            } else {
                failed = true;
            }
        }
        (writes, failed)
    }
}

/// Registers changed by [`apply_blcg_slcg`]: BLCG with the original value, SLCG with the
/// table's `second` (disabled) value.
#[derive(Debug, Clone, Copy)]
pub struct CgSaved {
    pub blcg: SavedRegs,
    pub slcg: SavedRegs,
}

impl CgSaved {
    pub const fn zeroed() -> Self {
        Self {
            blcg: SavedRegs::zeroed(),
            slcg: SavedRegs::zeroed(),
        }
    }
}

/// Combined heap-allocated GM200 clock-gating baseline for one active runtime session.
#[derive(Debug, Clone, Copy)]
pub struct Gm200CgState {
    pub cg: CgSaved,
    pub elcg: ElcgSaved,
}

/// Applies opt-in GM200 BLCG and/or SLCG tables, recording every successful write in `saved`.
/// BLCG registers that read back a PRI fault are skipped. Returns the number of successful
/// register writes.
pub fn apply_blcg_slcg<I: RegisterIo>(io: &mut I, mode: CgMode, saved: &mut CgSaved) -> u32 {
    saved.blcg.count = 0;
    saved.slcg.count = 0;
    for &tbl in mode.tables() {
        if mode.do_blcg() {
            if let Some((_, entries)) = BLCG.iter().find(|e| e.0 == tbl) {
                for &(reg, val) in *entries {
                    match io.read32(reg) {
                        Ok(orig) if !is_pri_fault_word(orig) => {
                            saved.blcg.write(io, reg, val, orig);
                        }
                        _ => {}
                    }
                }
            }
        }
        if mode.do_slcg() {
            if let Some((_, entries)) = SLCG.iter().find(|e| e.0 == tbl) {
                for &(reg, first, second) in *entries {
                    saved.slcg.write(io, reg, first, second);
                }
            }
        }
    }
    (saved.blcg.count + saved.slcg.count) as u32
}

/// Restores the recorded SLCG registers to their `second` (disabled) values, then the recorded
/// BLCG originals, each in reverse write order. Returns `(writes, failed)`.
pub fn restore_blcg_slcg<I: RegisterIo>(io: &mut I, saved: &CgSaved) -> (u32, bool) {
    let (slcg_writes, slcg_failed) = saved.slcg.restore(io, false);
    let (blcg_writes, blcg_failed) = saved.blcg.restore(io, true);
    (slcg_writes + blcg_writes, slcg_failed || blcg_failed)
}

#[cfg(test)]
mod tests {
    extern crate alloc;
    use super::*;
    use alloc::collections::{BTreeMap, BTreeSet};
    use alloc::vec::Vec;
    use nv_rs_abi::NvStatus;

    struct MockIo {
        regs: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        reads: Vec<u32>,
        fail_writes: BTreeSet<u32>,
        ignore_write: Option<u32>,
        fail_read: Option<u32>,
    }

    impl MockIo {
        fn new() -> Self {
            Self {
                regs: BTreeMap::new(),
                writes: Vec::new(),
                reads: Vec::new(),
                fail_writes: BTreeSet::new(),
                ignore_write: None,
                fail_read: None,
            }
        }
    }

    impl RegisterIo for MockIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.reads.push(offset);
            if self.fail_read == Some(offset) {
                return Err(NvStatus(0x40));
            }
            Ok(*self.regs.get(&offset).unwrap_or(&baseline(offset)))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_writes.contains(&offset) {
                return Err(NvStatus(0x40));
            }
            self.writes.push((offset, value));
            if self.ignore_write != Some(offset) {
                self.regs.insert(offset, value);
            }
            Ok(())
        }
    }

    /// Distinct non-faulting value of an unwritten register.
    fn baseline(reg: u32) -> u32 {
        0x5500_0000 ^ reg
    }

    /// Every apply and restore write of `mode`, built from the stock tables, without `skip`.
    fn expected_writes(mode: CgMode, skip: &[u32]) -> (Vec<(u32, u32)>, Vec<(u32, u32)>) {
        let mut apply = Vec::new();
        let mut blcg = Vec::new();
        let mut slcg = Vec::new();
        for &tbl in mode.tables() {
            if mode.do_blcg() {
                for (_, rows) in BLCG.iter().filter(|e| e.0 == tbl) {
                    for &(reg, val) in rows.iter().filter(|r| !skip.contains(&r.0)) {
                        apply.push((reg, val));
                        blcg.push((reg, baseline(reg)));
                    }
                }
            }
            if mode.do_slcg() {
                for (_, rows) in SLCG.iter().filter(|e| e.0 == tbl) {
                    for &(reg, first, second) in rows.iter().filter(|r| !skip.contains(&r.0)) {
                        apply.push((reg, first));
                        slcg.push((reg, second));
                    }
                }
            }
        }
        let restore = slcg
            .into_iter()
            .rev()
            .chain(blcg.into_iter().rev())
            .collect();
        (apply, restore)
    }

    #[test]
    fn saved_lists_cover_all_gm200_tables() {
        let blcg: usize = ALL_POWERED_CG_TABLES
            .iter()
            .filter_map(|t| BLCG.iter().find(|e| e.0 == *t))
            .map(|(_, rows)| rows.len())
            .sum();
        let slcg: usize = ALL_POWERED_CG_TABLES
            .iter()
            .filter_map(|t| SLCG.iter().find(|e| e.0 == *t))
            .map(|(_, rows)| rows.len())
            .sum();
        assert_eq!((blcg, slcg), (83, 79));
        assert!(blcg <= CG_MAX_SAVED && slcg <= CG_MAX_SAVED);
    }

    #[test]
    fn modes_reject_out_of_range_and_off_does_no_io() {
        assert_eq!(CgMode::from_param(5), None);
        for (param, mode) in [
            (0, Some(ElcgMode::Off)),
            (1, Some(ElcgMode::EnableAll)),
            (2, Some(ElcgMode::Off)),
            (3, Some(ElcgMode::InitOnly)),
            (4, Some(ElcgMode::StockFirstEight)),
            (5, None),
        ] {
            assert_eq!(elcg_mode_from_param(param), mode, "gm200_elcg={param}");
        }
        let mut io = MockIo::new();
        let mut saved = CgSaved::zeroed();
        assert_eq!(apply_blcg_slcg(&mut io, CgMode::Off, &mut saved), 0);
        assert_eq!(restore_blcg_slcg(&mut io, &saved), (0, false));
        assert!(io.reads.is_empty() && io.writes.is_empty());
    }

    #[test]
    fn every_mode_applies_and_restores_the_full_write_sequence() {
        // One register reads a PRI fault word: it must be skipped and never overwritten.
        let fault_reg = BLCG[0].1[0].0;
        for mode in [
            CgMode::ActiveBoth,
            CgMode::ActiveBlcg,
            CgMode::ActiveSlcg,
            CgMode::AllPoweredBoth,
        ] {
            let (apply, restore) = expected_writes(mode, &[fault_reg]);
            let mut io = MockIo::new();
            io.regs.insert(fault_reg, 0xbadf_5040);
            let mut saved = CgSaved::zeroed();
            let writes = apply_blcg_slcg(&mut io, mode, &mut saved);
            assert_eq!(writes as usize, apply.len(), "{mode:?}");
            assert_eq!(io.writes, apply, "{mode:?}");
            for &(reg, value) in &apply {
                assert_eq!(io.regs[&reg], value, "{mode:?} reg {reg:#x}");
            }
            if mode == CgMode::AllPoweredBoth {
                assert_eq!(saved.blcg.count, 83 - 1);
            }

            io.writes.clear();
            let result = restore_blcg_slcg(&mut io, &saved);
            assert_eq!(result, (restore.len() as u32, false), "{mode:?}");
            assert_eq!(io.writes, restore, "{mode:?}");
            for &(reg, value) in &restore {
                assert_eq!(io.regs[&reg], value, "{mode:?} reg {reg:#x}");
            }
            assert_eq!(io.regs[&fault_reg], 0xbadf_5040);
        }
    }

    #[test]
    fn partial_apply_restores_only_the_registers_it_wrote() {
        let failed = [0x26a4, 0x26ac, 0x41_a17c]; // one BLCG and two SLCG registers
        let (apply, restore) = expected_writes(CgMode::ActiveBoth, &failed);
        let mut io = MockIo::new();
        io.fail_writes.extend(failed);
        let mut saved = CgSaved::zeroed();
        let writes = apply_blcg_slcg(&mut io, CgMode::ActiveBoth, &mut saved);
        assert_eq!(writes as usize, apply.len());
        assert_eq!(io.writes, apply);

        // The registers accept writes again, but teardown must leave them alone.
        io.fail_writes.clear();
        io.writes.clear();
        let result = restore_blcg_slcg(&mut io, &saved);
        assert_eq!(result, (restore.len() as u32, false));
        assert_eq!(io.writes, restore);
    }

    #[test]
    fn blcg_readback_failures_do_not_stop_the_remaining_restores() {
        let mut saved = CgSaved::zeroed();
        saved.blcg.count = 2;
        saved.blcg.entries[0] = (0x1c00, 0x77);
        saved.blcg.entries[1] = (0x104f24, 0x88);

        for dropped in [true, false] {
            let mut io = MockIo::new();
            if dropped {
                io.ignore_write = Some(0x104f24);
            } else {
                io.fail_read = Some(0x104f24);
            }
            assert_eq!(restore_blcg_slcg(&mut io, &saved), (2, true));
            assert_eq!(io.regs[&0x1c00], 0x77);
        }
    }

    #[test]
    fn failed_restore_is_reported_and_can_be_repeated() {
        let (_, restore) = expected_writes(CgMode::ActiveBoth, &[]);
        let mut io = MockIo::new();
        let mut saved = CgSaved::zeroed();
        apply_blcg_slcg(&mut io, CgMode::ActiveBoth, &mut saved);

        io.fail_writes.insert(0x26ac);
        let result = restore_blcg_slcg(&mut io, &saved);
        assert_eq!(result, (restore.len() as u32 - 1, true));

        io.fail_writes.clear();
        io.writes.clear();
        let result = restore_blcg_slcg(&mut io, &saved);
        assert_eq!(result, (restore.len() as u32, false));
        assert_eq!(io.writes, restore);
    }
}
