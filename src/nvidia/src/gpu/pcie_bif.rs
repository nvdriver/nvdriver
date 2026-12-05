//! PCIe Gen1–Gen5 Link Speed Switching & ASPM Controller (`OBJBIF`).
//!
//! Implements GV100–Blackwell XVE/XP PCIe link status inspection, dynamic Gen1–Gen5
//! target link speed programming, and ASPM L0s/L1 control (`RMEnableASPMAtLoad`,
//! `RMDisableGpuASPMFlags`, `RMBifAggressiveAspm`, `RMAspmL1War3729821`).

use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_XVE_LINK_CONTROL_STATUS` (PCIe capability Link Control/Status mirrored in BAR0).
pub const NV_XVE_LINK_CONTROL_STATUS: u32 = 0x0008_8088;
/// `NV_XVE_LINK_CONTROL_STATUS_2` (Target Link Speed in bits `[3:0]`).
pub const NV_XVE_LINK_CONTROL_STATUS_2: u32 = 0x0008_80a8;
/// `NV_XVE_PRIV_XV_0` (ASPM CYAs / L0s & L1 hardware disables).
pub const NV_XVE_PRIV_XV_0: u32 = 0x0008_8150;

pub const LINK_CTRL_RETRAIN_BIT: u32 = 1 << 5;
pub const LINK_STATUS_TRAINING_BIT: u32 = 1 << 27;
pub const LINK_CTRL_ASPM_MASK: u32 = 0x3;

/// Standard PCIe link generations (encoded 1..=5 in `LINK_STATUS[19:16]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum PcieSpeed {
    Gen1 = 1,
    Gen2 = 2,
    Gen3 = 3,
    Gen4 = 4,
    Gen5 = 5,
}

impl PcieSpeed {
    pub const fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Gen1),
            2 => Some(Self::Gen2),
            3 => Some(Self::Gen3),
            4 => Some(Self::Gen4),
            5 => Some(Self::Gen5),
            _ => None,
        }
    }

    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::Gen1),
            2 => Some(Self::Gen2),
            3 => Some(Self::Gen3),
            4 => Some(Self::Gen4),
            5 => Some(Self::Gen5),
            _ => None,
        }
    }

    /// Raw transfer rate per lane in MT/s.
    pub const fn mega_transfers_per_second(self) -> u32 {
        match self {
            Self::Gen1 => 2_500,
            Self::Gen2 => 5_000,
            Self::Gen3 => 8_000,
            Self::Gen4 => 16_000,
            Self::Gen5 => 32_000,
        }
    }
}

/// Resolves the effective `force_pcie_gen` setting for `(domain, bus, dev, func)`:
/// returns a matching entry from `force_pcie_gen_map` (including explicit `0` to disable on
/// a specific GPU/riser), otherwise falls back to the global `force_pcie_gen` parameter (#168).
#[inline]
pub fn effective_pcie_gen_for_bdf(
    global_gen: u32,
    map_spec: &[u8],
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> u32 {
    if !map_spec.is_empty() {
        if let Some(val) =
            crate::gpu::hbm_clock::parse_bdf_clock_override_bytes(map_spec, domain, bus, dev, func)
        {
            return val;
        }
    }
    global_gen
}

/// PCIe Active State Power Management (ASPM) mode (`LINK_CONTROL[1:0]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AspmMode {
    Disabled = 0,
    L0s = 1,
    L1 = 2,
    L0sL1 = 3,
}

/// Live PCIe link telemetry (`0x208018*` `NV2080_CTRL_CMD_BUS_GET_PCI_INFO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieLinkStatus {
    pub speed: PcieSpeed,
    pub width: u8,
    pub aspm: AspmMode,
}

/// Per-GPU `OBJBIF` PCIe link & ASPM state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieBifState {
    pub max_speed: PcieSpeed,
    pub aspm_l1_war_3729821: bool,
    pub disable_aspm_flags: u32,
}

impl Default for PcieBifState {
    fn default() -> Self {
        Self::new(PcieSpeed::Gen3)
    }
}

impl PcieBifState {
    pub const fn new(max_speed: PcieSpeed) -> Self {
        Self {
            max_speed,
            aspm_l1_war_3729821: false,
            disable_aspm_flags: 0,
        }
    }

    /// Reads current PCIe link speed, negotiated lane width, and ASPM mode from `NV_XVE_LINK_CONTROL_STATUS`.
    pub fn read_link_status(&self, io: &mut impl RegisterIo) -> Result<PcieLinkStatus, NvStatus> {
        let reg = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        let raw_speed = ((reg >> 16) & 0xf) as u8;
        let width = ((reg >> 20) & 0x3f) as u8;
        let aspm = match (reg & LINK_CTRL_ASPM_MASK) as u8 {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        };
        let speed = PcieSpeed::from_raw(raw_speed).unwrap_or(PcieSpeed::Gen1);
        Ok(PcieLinkStatus { speed, width, aspm })
    }

    /// Programs target PCIe generation in `NV_XVE_LINK_CONTROL_STATUS_2` and triggers link retrain.
    pub fn set_target_speed(
        &self,
        io: &mut impl RegisterIo,
        target: PcieSpeed,
    ) -> Result<(), NvStatus> {
        if target > self.max_speed {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        let cur2 = io.read32(NV_XVE_LINK_CONTROL_STATUS_2)?;
        let next2 = (cur2 & !0xf) | (target as u32);
        io.write32(NV_XVE_LINK_CONTROL_STATUS_2, next2)?;
        let cur1 = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT)
    }

    /// Forces a target PCIe generation (`#168`: mining card Gen1->Gen2 / legacy host Gen3),
    /// clamping to `min(self.max_speed, upstream_max)`, polling `LINK_STATUS_TRAINING_BIT` to
    /// completion, and restoring the original target if the link fails to reach
    /// the requested speed at its previous width.
    pub fn force_link_speed_with_retrain(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        let before = self.read_link_status(io)?;
        let effective = requested.min(self.max_speed).min(upstream_max);
        if before.speed >= effective {
            return Ok((before.speed, before.speed));
        }
        let original = io.read32(NV_XVE_LINK_CONTROL_STATUS_2)?;
        let control = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        io.write32(
            NV_XVE_LINK_CONTROL_STATUS_2,
            (original & !0xf) | (effective as u32),
        )?;

        let result = (|| {
            io.write32(NV_XVE_LINK_CONTROL_STATUS, control | LINK_CTRL_RETRAIN_BIT)?;
            for _ in 0..200 {
                let status = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
                if (status & LINK_STATUS_TRAINING_BIT) == 0 {
                    let speed = PcieSpeed::from_raw(((status >> 16) & 0xf) as u8);
                    let width = ((status >> 20) & 0x3f) as u8;
                    if let Some(speed) = speed {
                        if speed >= effective && width >= before.width && width != 0 {
                            return Ok((before.speed, speed));
                        }
                    }
                }
                delay_us(500);
            }
            Err(NvStatus(0x65)) // NV_ERR_TIMEOUT
        })();
        if result.is_err() {
            io.write32(NV_XVE_LINK_CONTROL_STATUS_2, original)?;
        }
        result
    }

    /// Configures PCIe ASPM mode while respecting `RMDisableGpuASPMFlags` and `RMAspmL1War3729821`.
    pub fn configure_aspm(
        &self,
        io: &mut impl RegisterIo,
        requested: AspmMode,
    ) -> Result<AspmMode, NvStatus> {
        let mut bits = requested as u32;
        if self.aspm_l1_war_3729821 || (self.disable_aspm_flags & 0x2) != 0 {
            bits &= !0x2; // mask L1
        }
        if (self.disable_aspm_flags & 0x1) != 0 {
            bits &= !0x1; // mask L0s
        }
        let cur = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        io.write32(
            NV_XVE_LINK_CONTROL_STATUS,
            (cur & !LINK_CTRL_ASPM_MASK) | bits,
        )?;
        Ok(match bits {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBifRegs {
        lcs: u32,
        lcs2: u32,
    }

    impl RegisterIo for MockBifRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => self.lcs = value,
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn bif_reads_gen3_x16_switches_speed_and_applies_aspm_war() {
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (3 << 16), // Gen3 x16
            lcs2: 3,
        };
        let mut bif = PcieBifState::new(PcieSpeed::Gen3);
        let st = bif.read_link_status(&mut regs).unwrap();
        assert_eq!(st.speed, PcieSpeed::Gen3);
        assert_eq!(st.width, 16);

        assert_eq!(
            bif.set_target_speed(&mut regs, PcieSpeed::Gen4),
            Err(NvStatus(0x1f))
        );
        bif.set_target_speed(&mut regs, PcieSpeed::Gen1).unwrap();
        assert_eq!(regs.lcs2 & 0xf, 1);
        assert_ne!(regs.lcs & LINK_CTRL_RETRAIN_BIT, 0);

        bif.aspm_l1_war_3729821 = true;
        let eff = bif.configure_aspm(&mut regs, AspmMode::L0sL1).unwrap();
        assert_eq!(eff, AspmMode::L0s); // L1 masked by WAR 3729821
    }

    #[test]
    fn force_link_speed_restores_target_if_training_never_reaches_requested_speed() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for training in [0, LINK_STATUS_TRAINING_BIT] {
            let mut regs = MockBifRegs {
                lcs: (16 << 20) | (1 << 16) | training,
                lcs2: 0x21,
            };
            assert_eq!(
                bif.force_link_speed_with_retrain(
                    &mut regs,
                    PcieSpeed::Gen3,
                    PcieSpeed::Gen2,
                    |_| {}
                ),
                Err(NvStatus(0x65))
            );
            assert_eq!(regs.lcs2, 0x21);
        }
    }

    #[test]
    fn force_link_speed_accepts_only_a_completed_retrain_at_the_previous_width() {
        struct TrainingRegs {
            inner: MockBifRegs,
            negotiated_width: u32,
            first_write: Option<(u32, u32)>,
        }
        impl RegisterIo for TrainingRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }

            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.first_write.get_or_insert((offset, value));
                self.inner.write32(offset, value)?;
                if offset == NV_XVE_LINK_CONTROL_STATUS && value & LINK_CTRL_RETRAIN_BIT != 0 {
                    self.inner.lcs =
                        (self.negotiated_width << 20) | ((self.inner.lcs2 & 0xf) << 16);
                }
                Ok(())
            }
        }

        let bif = PcieBifState::new(PcieSpeed::Gen4);
        for (before, width, expected, target) in [
            (1, 16, Ok((PcieSpeed::Gen1, PcieSpeed::Gen2)), 0x22),
            (1, 8, Err(NvStatus(0x65)), 0x21),
            (3, 16, Ok((PcieSpeed::Gen3, PcieSpeed::Gen3)), 0x21),
        ] {
            let mut regs = TrainingRegs {
                inner: MockBifRegs {
                    lcs: (16 << 20) | (before << 16),
                    lcs2: 0x21,
                },
                negotiated_width: width,
                first_write: None,
            };
            assert_eq!(
                bif.force_link_speed_with_retrain(
                    &mut regs,
                    PcieSpeed::Gen4,
                    PcieSpeed::Gen2,
                    |_| {}
                ),
                expected
            );
            assert_eq!(regs.inner.lcs2, target);
            if before == 1 {
                assert_eq!(regs.first_write, Some((NV_XVE_LINK_CONTROL_STATUS_2, 0x22)));
            } else {
                assert_eq!(regs.first_write, None);
            }
        }
    }

    #[test]
    fn per_bdf_pcie_gen_map_overrides_global() {
        let map = b"0000:01:00.0=2, 02:00.0=0, 0001:81:00.0=3";
        assert_eq!(effective_pcie_gen_for_bdf(3, map, 0, 0x01, 0, 0), 2);
        assert_eq!(effective_pcie_gen_for_bdf(3, map, 0, 0x02, 0, 0), 0);
        assert_eq!(effective_pcie_gen_for_bdf(0, map, 1, 0x81, 0, 0), 3);
        assert_eq!(effective_pcie_gen_for_bdf(2, map, 0, 0x03, 0, 0), 2);
    }
}
