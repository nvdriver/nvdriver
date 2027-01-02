//! GP102 (GTX 1080 Ti / Tesla P40) GPU Boost 3.0 VBIOS table parsers (`gp10x_boost3_vbios`).
//!
//! Standalone `no_std` core parser module extracting and structurally validating the BIT `P` v2
//! and DCB 4.1 VBIOS inputs consumed by [`super::gp10x_boost3_governor`]:
//! - Factory OC GPC2CLK delta (`BIT 'P' +0x98`)
//! - Voltage Rail `relLimitVfeEquIdx` (`BIT 'P' +0x68`)
//! - Power Policy v3.0 `TOTAL_GPU` envelope (`BIT 'P' +0x2c`)
//! - Thermal Policy v1.0 target temperature (`BIT 'P' +0x50`)
//! - DCB 4.1 I2C / EXTDEV v4.0 + Power Sensors / ICCSENSE v2.0 INA3221 coordinates (`BIT 'P' +0x28`)
//!
//! Evidence classes:
//! - Open source:
//!   - Linux v6.8 / v7.3 Nouveau (MIT): `nvkm/subdev/bios/{extdev,i2c,iccsense}.c`
//!     (DCB 4.1 I2C port mapping, EXTDEV v4.0 INA3221 `0x4e`, ICCSENSE v2.0)
//!   - `NVIDIA/open-gpu-doc` `BIOS-Information-Table.html`: BIT `P` v2 pointers
//!     `+0x28` (Power Sensors), `+0x2c` (Power Policy), `+0x50` (Thermal Policy),
//!     `+0x68` (Voltage Rail)
//! - Original-driver mmiotrace observation (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt`,
//!   NVIDIA 580.178.04 on GP102 `10de:1b06`, VBIOS `86.02.39.00.90`):
//!   - `CLK_01` `dom[0]+0x24 = 0x000251c0` (+152,000 kHz GPC2CLK factory offset from BIT `P` +0x98)
//!   - `PMGR_2A` / `PMGR_27` (L753760-L759629): INA3221 at port 2, 7-bit addr `0x40`,
//!     3 channels at `0x0500` UFXP8.8 = 5.0 mOhm each.

use super::{
    gp107_voltage,
    gp10x_boost3_governor::{
        gp102_boost3_in_scope, power_envelope_mw, Ina3221Config, DEFAULT_THERMAL_TARGET_C,
        MAX_FACTORY_DELTA_KHZ, MIN_THERMAL_TARGET_C, PCI_ID_TESLA_P40,
    },
    pmgr_i2c::PMGR_I2C_MAX_PORTS,
    rom_bit,
};
use crate::le;

const BIT_P_ICCSENSE_PTR: usize = 0x28;
const BIT_P_POWER_POLICY_PTR: usize = 0x2c;
const BIT_P_THERM_POLICY_PTR: usize = 0x50;
const BIT_P_VOLT_RAIL_PTR: usize = 0x68;
const BIT_P_FACTORY_OC_PTR: usize = 0x98;

const EXTDEV_TYPE_INA3221: u8 = 0x4e;
const POWER_POLICY_TYPE_TOTAL_GPU: u8 = 0x21;

/// Diagnostic code emitted on clean GP102 Boost 3.0 VBIOS/bring-up refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Boost3Refusal {
    UnsupportedDevice = 1,
    BitOrPerfToken = 2,
    VoltRailTable = 3,
    PowerPolicyTable = 4,
    ThermalPolicyTable = 5,
    Ina3221Vbios = 6,
    FactoryOcTable = 7,
    Ina3221LiveProbe = 8,
    PmuVfeMonitor = 9,
    LadderBuild = 10,
}

/// Validated VBIOS configuration for GP102 GPU Boost 3.0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boost3VbiosConfig {
    pub factory_delta_khz: i32,
    pub rel_vfe_idx: u8,
    pub min_power_mw: u32,
    pub rated_power_mw: u32,
    pub max_power_mw: u32,
    pub thermal_target_c: u32,
    pub ina3221: Ina3221Config,
}

fn parse_factory_oc_delta_khz(rom: &[u8], perf: &[u8]) -> Result<i32, Boost3Refusal> {
    let Some(ptr) = le::get::u32(perf, BIT_P_FACTORY_OC_PTR).filter(|&p| p != 0) else {
        return Ok(0);
    };
    let tbl = rom
        .get(ptr as usize..)
        .ok_or(Boost3Refusal::FactoryOcTable)?;
    if tbl.len() < 6 || tbl[0] != 0x10 || tbl[1] < 6 || tbl[2] < 5 || tbl[3] == 0 {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    let hsz = usize::from(tbl[1]);
    let esz = usize::from(tbl[2]);
    let end = hsz.checked_add(esz).ok_or(Boost3Refusal::FactoryOcTable)?;
    let entry0 = tbl.get(hsz..end).ok_or(Boost3Refusal::FactoryOcTable)?;
    if entry0[0] == 0 {
        return Ok(0);
    }
    if entry0[0] != 1 {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    let delta_khz = le::get::u32(entry0, 1)
        .map(|raw| raw as i32)
        .ok_or(Boost3Refusal::FactoryOcTable)?;
    if !(0..=MAX_FACTORY_DELTA_KHZ).contains(&delta_khz) || delta_khz % 1000 != 0 {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    Ok(delta_khz)
}

fn parse_volt_rail_rel_vfe(rom: &[u8], perf: &[u8]) -> Result<u8, Boost3Refusal> {
    let ptr = le::get::u32(perf, BIT_P_VOLT_RAIL_PTR)
        .filter(|&p| p != 0)
        .ok_or(Boost3Refusal::VoltRailTable)? as usize;
    let tbl = rom.get(ptr..).ok_or(Boost3Refusal::VoltRailTable)?;
    if tbl.len() < 5 || tbl[0] != 0x10 || tbl[1] < 5 || tbl[2] < 11 || tbl[3] == 0 {
        return Err(Boost3Refusal::VoltRailTable);
    }
    let hsz = usize::from(tbl[1]);
    let esz = usize::from(tbl[2]);
    let end = hsz.checked_add(esz).ok_or(Boost3Refusal::VoltRailTable)?;
    let rail0 = tbl.get(hsz..end).ok_or(Boost3Refusal::VoltRailTable)?;
    let rel_vfe = rail0[4];
    if rel_vfe == u8::MAX {
        return Err(Boost3Refusal::VoltRailTable);
    }
    Ok(rel_vfe)
}

fn parse_power_limits_mw(rom: &[u8], perf: &[u8]) -> Result<(u32, u32, u32), Boost3Refusal> {
    let ptr = le::get::u32(perf, BIT_P_POWER_POLICY_PTR)
        .filter(|&p| p != 0)
        .ok_or(Boost3Refusal::PowerPolicyTable)? as usize;
    let tbl = rom.get(ptr..).ok_or(Boost3Refusal::PowerPolicyTable)?;
    if tbl.len() < 38 || tbl[0] != 0x30 || tbl[1] < 38 || tbl[2] < 46 || tbl[3] == 0 {
        return Err(Boost3Refusal::PowerPolicyTable);
    }
    let hsz = usize::from(tbl[1]);
    let esz = usize::from(tbl[2]);
    let cnt = usize::from(tbl[3]);
    let total = cnt
        .checked_mul(esz)
        .and_then(|n| hsz.checked_add(n))
        .ok_or(Boost3Refusal::PowerPolicyTable)?;
    let entries = tbl.get(hsz..total).ok_or(Boost3Refusal::PowerPolicyTable)?;
    for entry in entries.chunks_exact(esz) {
        if entry[0] == POWER_POLICY_TYPE_TOTAL_GPU && entry[1] == 0 {
            let min_mw = le::get::u32(entry, 2).ok_or(Boost3Refusal::PowerPolicyTable)?;
            let rated_mw = le::get::u32(entry, 6).ok_or(Boost3Refusal::PowerPolicyTable)?;
            let max_mw = le::get::u32(entry, 10).ok_or(Boost3Refusal::PowerPolicyTable)?;
            return power_envelope_mw(min_mw, rated_mw, max_mw)
                .ok_or(Boost3Refusal::PowerPolicyTable);
        }
    }
    Err(Boost3Refusal::PowerPolicyTable)
}

/// Parse the Thermal Policy v1.0 target temperature.
///
/// Returns `Ok(None)` when the VBIOS explicitly omits a thermal policy target
/// (`BIT 'P' +0x50 == 0`, zero entries, or `target_idx == 0xff`, as on passive datacenter
/// Tesla P40 boards), and `Err(Boost3Refusal::ThermalPolicyTable)` on malformed headers or
/// out-of-range active entries.
fn parse_thermal_target_c(rom: &[u8], perf: &[u8]) -> Result<Option<u32>, Boost3Refusal> {
    let Some(ptr) = le::get::u32(perf, BIT_P_THERM_POLICY_PTR).filter(|&p| p != 0) else {
        return Ok(None);
    };
    let tbl = rom
        .get(ptr as usize..)
        .ok_or(Boost3Refusal::ThermalPolicyTable)?;
    if tbl.len() < 6 || tbl[0] != 0x10 || tbl[1] < 6 || tbl[2] < 28 {
        return Err(Boost3Refusal::ThermalPolicyTable);
    }
    let cnt = usize::from(tbl[3]);
    let target_idx_raw = tbl[4];
    if cnt == 0 || target_idx_raw == u8::MAX {
        return Ok(None);
    }
    let hsz = usize::from(tbl[1]);
    let esz = usize::from(tbl[2]);
    let target_idx = usize::from(target_idx_raw);
    if target_idx >= cnt {
        return Err(Boost3Refusal::ThermalPolicyTable);
    }
    let off = target_idx
        .checked_mul(esz)
        .and_then(|n| hsz.checked_add(n))
        .ok_or(Boost3Refusal::ThermalPolicyTable)?;
    let end = off
        .checked_add(esz)
        .ok_or(Boost3Refusal::ThermalPolicyTable)?;
    let entry = tbl.get(off..end).ok_or(Boost3Refusal::ThermalPolicyTable)?;
    if entry[0] != 1 {
        return Err(Boost3Refusal::ThermalPolicyTable);
    }
    let raw = le::get::u16(entry, 2).ok_or(Boost3Refusal::ThermalPolicyTable)?;
    if raw >= 0x8000 {
        return Err(Boost3Refusal::ThermalPolicyTable);
    }
    let target_c = u32::from(raw >> 5);
    if !(MIN_THERMAL_TARGET_C..=DEFAULT_THERMAL_TARGET_C).contains(&target_c) {
        return Err(Boost3Refusal::ThermalPolicyTable);
    }
    Ok(Some(target_c))
}

fn parse_ina3221_vbios(rom: &[u8], perf: &[u8]) -> Result<Ina3221Config, Boost3Refusal> {
    // DCB 4.1 header -> I2C table (+0x04) and EXTDEV table (+0x12) (Nouveau bios/{i2c,extdev}.c).
    let dcb_ptr = usize::from(
        le::get::u16(rom, 0x36)
            .filter(|&p| p != 0)
            .ok_or(Boost3Refusal::Ina3221Vbios)?,
    );
    let dcb = rom.get(dcb_ptr..).ok_or(Boost3Refusal::Ina3221Vbios)?;
    if dcb.len() < 0x16 || dcb[0] != 0x41 || dcb[1] < 0x16 {
        return Err(Boost3Refusal::Ina3221Vbios);
    }
    let i2c_ptr = usize::from(
        le::get::u16(dcb, 4)
            .filter(|&p| p != 0)
            .ok_or(Boost3Refusal::Ina3221Vbios)?,
    );
    let ext_ptr = usize::from(
        le::get::u16(dcb, 0x12)
            .filter(|&p| p != 0)
            .ok_or(Boost3Refusal::Ina3221Vbios)?,
    );
    let i2c = rom.get(i2c_ptr..).ok_or(Boost3Refusal::Ina3221Vbios)?;
    let ext = rom.get(ext_ptr..).ok_or(Boost3Refusal::Ina3221Vbios)?;
    if i2c.len() < 6 || i2c[0] != 0x41 || i2c[1] < 6 || i2c[2] == 0 || i2c[3] < 4 {
        return Err(Boost3Refusal::Ina3221Vbios);
    }
    if ext.len() < 5 || ext[0] != 0x40 || ext[1] < 5 || ext[2] == 0 || ext[3] < 4 {
        return Err(Boost3Refusal::Ina3221Vbios);
    }

    // BIT 'P' +0x28 Power Sensors / ICCSENSE v2.0 (Nouveau bios/iccsense.c + PMGR_27 mmiotrace).
    let ps_ptr = le::get::u32(perf, BIT_P_ICCSENSE_PTR)
        .filter(|&p| p != 0)
        .ok_or(Boost3Refusal::Ina3221Vbios)? as usize;
    let ps = rom.get(ps_ptr..).ok_or(Boost3Refusal::Ina3221Vbios)?;
    if ps.len() < 8 || ps[0] != 0x20 || ps[1] < 8 || ps[2] < 13 || ps[3] == 0 {
        return Err(Boost3Refusal::Ina3221Vbios);
    }
    let ps_hsz = usize::from(ps[1]);
    let ps_esz = usize::from(ps[2]);
    let ps_cnt = usize::from(ps[3]);
    let ps_end = ps_cnt
        .checked_mul(ps_esz)
        .and_then(|n| ps_hsz.checked_add(n))
        .ok_or(Boost3Refusal::Ina3221Vbios)?;
    let ps_entries = ps.get(ps_hsz..ps_end).ok_or(Boost3Refusal::Ina3221Vbios)?;

    for entry in ps_entries.chunks_exact(ps_esz) {
        if entry[0] != 1 {
            continue;
        }
        let ext_id = usize::from(entry[1]);
        if ext_id >= usize::from(ext[2]) {
            continue;
        }
        let ext_esz = usize::from(ext[3]);
        let Some(ext_off) = ext_id
            .checked_mul(ext_esz)
            .and_then(|n| usize::from(ext[1]).checked_add(n))
        else {
            continue;
        };
        let Some(ext_end) = ext_off.checked_add(ext_esz) else {
            continue;
        };
        let Some(ext_row) = ext.get(ext_off..ext_end) else {
            continue;
        };
        if ext_row[0] != EXTDEV_TYPE_INA3221 {
            continue;
        }
        if ext_row[1] & 1 != 0 {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        let addr_7bit = ext_row[1] >> 1;
        if !(0x40..=0x43).contains(&addr_7bit) {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        let bus_sel = usize::from((ext_row[2] >> 4) & 1);
        let ccb_idx = usize::from(i2c[4 + bus_sel]);
        if ccb_idx >= usize::from(i2c[2]) {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        let ccb_esz = usize::from(i2c[3]);
        let ccb_off = ccb_idx
            .checked_mul(ccb_esz)
            .and_then(|n| usize::from(i2c[1]).checked_add(n))
            .ok_or(Boost3Refusal::Ina3221Vbios)?;
        let ccb_end = ccb_off
            .checked_add(ccb_esz)
            .ok_or(Boost3Refusal::Ina3221Vbios)?;
        let ccb_row = i2c
            .get(ccb_off..ccb_end)
            .ok_or(Boost3Refusal::Ina3221Vbios)?;
        let drive_port =
            u32::from(le::get::u16(ccb_row, 0).ok_or(Boost3Refusal::Ina3221Vbios)? & 0x1f);
        if drive_port >= PMGR_I2C_MAX_PORTS {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        // Pascal ICCSENSE v2.0 stores three UFXP8.8 mOhm shunt values at entry[5..11]:
        // fractional byte at 5+2*i, integer mOhm at 6+2*i (verified vs mmiotrace PMGR_27 0x0500).
        let mut shunt_mohm = [0u32; 3];
        let mut any_nonzero = false;
        for (ch, dst) in shunt_mohm.iter_mut().enumerate() {
            let frac = entry[5 + ch * 2];
            let whole = entry[6 + ch * 2];
            if frac != 0 || whole > 20 {
                return Err(Boost3Refusal::Ina3221Vbios);
            }
            *dst = u32::from(whole);
            if whole != 0 {
                any_nonzero = true;
            }
        }
        if !any_nonzero {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        return Ok(Ina3221Config {
            port: drive_port,
            addr_7bit,
            shunt_mohm,
        });
    }
    Err(Boost3Refusal::Ina3221Vbios)
}

impl Boost3VbiosConfig {
    /// Parse and structurally validate all VBIOS inputs required for GP102 Boost 3.0.
    pub fn from_rom(rom: &[u8], boot0: u32, pci_id: u32) -> Result<Self, Boost3Refusal> {
        if !gp102_boost3_in_scope(boot0, pci_id) {
            return Err(Boost3Refusal::UnsupportedDevice);
        }
        let perf = gp107_voltage::locate_token_v2(rom, rom_bit::BitTokenId::Perf)
            .map_err(|_| Boost3Refusal::BitOrPerfToken)?;
        let factory_delta_khz = parse_factory_oc_delta_khz(rom, perf)?;
        let rel_vfe_idx = parse_volt_rail_rel_vfe(rom, perf)?;
        let (min_power_mw, rated_power_mw, max_power_mw) = parse_power_limits_mw(rom, perf)?;
        let thermal_target_c = match parse_thermal_target_c(rom, perf)? {
            Some(target_c) => target_c,
            // Passive datacenter Tesla P40 VBIOS omits Thermal Policy target entry ("N/A");
            // fall back to 84 C (8 C below 92 C slowdown). Active-cooled boards require a target.
            None if pci_id == PCI_ID_TESLA_P40 => DEFAULT_THERMAL_TARGET_C,
            None => return Err(Boost3Refusal::ThermalPolicyTable),
        };
        let ina3221 = parse_ina3221_vbios(rom, perf)?;
        Ok(Self {
            factory_delta_khz,
            rel_vfe_idx,
            min_power_mw,
            rated_power_mw,
            max_power_mw,
            thermal_target_c,
            ina3221,
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::gp10x_boost3_governor::PCI_ID_GTX_1080_TI;

    const GP102_BOOT0: u32 = 0x1320_00a1;

    fn make_synthetic_gp102_rom(
        factory_delta_khz: i32,
        rated_power_mw: u32,
        thermal_target_c: u16,
        shunt_mohm: u8,
    ) -> std::vec::Vec<u8> {
        let mut rom = std::vec![0u8; 0x1000];
        let bit = 0x100usize;
        rom[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[bit + 8] = 12;
        rom[bit + 9] = 6;
        rom[bit + 10] = 1;
        let sum = rom[bit..bit + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit + 11] = 0u8.wrapping_sub(sum);
        let tok = bit + 12;
        rom[tok] = b'P';
        rom[tok + 1] = 2;
        rom[tok + 2..tok + 4].copy_from_slice(&0x9cu16.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&0x0200u16.to_le_bytes());

        rom[0x200 + BIT_P_ICCSENSE_PTR..0x200 + BIT_P_ICCSENSE_PTR + 4]
            .copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x200 + BIT_P_POWER_POLICY_PTR..0x200 + BIT_P_POWER_POLICY_PTR + 4]
            .copy_from_slice(&0x0500u32.to_le_bytes());
        rom[0x200 + BIT_P_THERM_POLICY_PTR..0x200 + BIT_P_THERM_POLICY_PTR + 4]
            .copy_from_slice(&0x0700u32.to_le_bytes());
        rom[0x200 + BIT_P_VOLT_RAIL_PTR..0x200 + BIT_P_VOLT_RAIL_PTR + 4]
            .copy_from_slice(&0x0800u32.to_le_bytes());
        rom[0x200 + BIT_P_FACTORY_OC_PTR..0x200 + BIT_P_FACTORY_OC_PTR + 4]
            .copy_from_slice(&0x0880u32.to_le_bytes());

        // DCB 4.1 @ 0x0900, I2C @ 0x0940, EXTDEV @ 0x0980.
        rom[0x36..0x38].copy_from_slice(&0x0900u16.to_le_bytes());
        rom[0x0900] = 0x41;
        rom[0x0901] = 0x23;
        rom[0x0904..0x0906].copy_from_slice(&0x0940u16.to_le_bytes());
        rom[0x0912..0x0914].copy_from_slice(&0x0980u16.to_le_bytes());
        // DCB I2C v4.1: primary idx = 2 -> entry 2 has drive port 2.
        rom[0x0940..0x0946].copy_from_slice(&[0x41, 6, 4, 4, 2, 0x0f]);
        rom[0x0946 + 2 * 4..0x0946 + 2 * 4 + 4].copy_from_slice(&[0xe2, 0x03, 0x00, 0x30]);
        // DCB EXTDEV v4.0: entry 0 = INA3221 @ 0x80 (7-bit 0x40), primary bus (0).
        rom[0x0980..0x0985].copy_from_slice(&[0x40, 5, 2, 4, 1]);
        rom[0x0985..0x0989].copy_from_slice(&[0x4e, 0x80, 0x00, 0x00]);

        // ICCSENSE v2.0 @ 0x0400: mode=1, extdev=0, 3x shunt_mohm.
        rom[0x0400..0x0408].copy_from_slice(&[0x20, 8, 21, 1, 0, 0, 0, 0]);
        rom[0x0408] = 1;
        rom[0x0409] = 0;
        rom[0x0408 + 6] = shunt_mohm;
        rom[0x0408 + 8] = shunt_mohm;
        rom[0x0408 + 10] = shunt_mohm;

        // Power Policy v3.0 @ 0x0500: 1 entry, type=0x21 ch=0.
        rom[0x0500..0x0504].copy_from_slice(&[0x30, 38, 46, 1]);
        let pp = 0x0500 + 38;
        rom[pp] = 0x21;
        rom[pp + 1] = 0;
        rom[pp + 2..pp + 6].copy_from_slice(&125_000u32.to_le_bytes());
        rom[pp + 6..pp + 10].copy_from_slice(&rated_power_mw.to_le_bytes());
        rom[pp + 10..pp + 14].copy_from_slice(&300_000u32.to_le_bytes());

        // Thermal Policy v1.0 @ 0x0700: target_idx=0, active entry target_c << 5.
        rom[0x0700..0x0706].copy_from_slice(&[0x10, 6, 28, 1, 0, 0xff]);
        let tp = 0x0706;
        rom[tp] = 1;
        rom[tp + 2..tp + 4].copy_from_slice(&(thermal_target_c << 5).to_le_bytes());

        // VoltRail v1.0 @ 0x0800: rel_vfe=0.
        rom[0x0800..0x0805].copy_from_slice(&[0x10, 5, 11, 1, 0]);
        rom[0x0805..0x0809].copy_from_slice(&800_000u32.to_le_bytes());
        rom[0x0809] = 0;

        // Factory OC v1.0 @ 0x0880: entry 0 = type 1, delta_khz.
        rom[0x0880..0x0886].copy_from_slice(&[0x10, 6, 5, 1, 5, 0]);
        rom[0x0886] = 1;
        rom[0x0887..0x088b].copy_from_slice(&factory_delta_khz.to_le_bytes());
        rom
    }

    #[test]
    fn vbios_config_parses_valid_and_rejects_bad_limits() {
        let rom = make_synthetic_gp102_rom(152_000, 250_000, 84, 5);
        let cfg = Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_GTX_1080_TI).unwrap();
        assert_eq!(cfg.factory_delta_khz, 152_000);
        assert_eq!(cfg.rel_vfe_idx, 0);
        assert_eq!(cfg.min_power_mw, 125_000);
        assert_eq!(cfg.rated_power_mw, 250_000);
        assert_eq!(cfg.max_power_mw, 300_000);
        assert_eq!(cfg.thermal_target_c, 84);
        assert_eq!(
            cfg.ina3221,
            Ina3221Config {
                port: 2,
                addr_7bit: 0x40,
                shunt_mohm: [5, 5, 5],
            }
        );

        // Wrong PCI ID or non-GP102 boot0 rejected.
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, 0x1b00_10de),
            Err(Boost3Refusal::UnsupportedDevice)
        );
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom, 0x1340_00a1, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::UnsupportedDevice)
        );
        // Excessive or non-MHz-aligned factory OC rejected; absent pointer yields 0.
        let bad_oc = make_synthetic_gp102_rom(300_000, 250_000, 84, 5);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
        let unaligned_oc = make_synthetic_gp102_rom(152_500, 250_000, 84, 5);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&unaligned_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
        let mut no_oc = rom.clone();
        no_oc[0x200 + BIT_P_FACTORY_OC_PTR..0x200 + BIT_P_FACTORY_OC_PTR + 4].fill(0);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&no_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .factory_delta_khz,
            0
        );
        // Excessive thermal target rejected on both GTX 1080 Ti and Tesla P40.
        let bad_th = make_synthetic_gp102_rom(152_000, 250_000, 92, 5);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_th, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_th, GP102_BOOT0, PCI_ID_TESLA_P40),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        // Zero shunts, odd 8-bit I2C addr, fractional shunt, or bad VoltRail rel_vfe rejected.
        let bad_sh = make_synthetic_gp102_rom(152_000, 250_000, 84, 0);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_sh, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        let mut odd_addr = rom.clone();
        odd_addr[0x0986] = 0x81;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&odd_addr, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        let mut frac_shunt = rom.clone();
        frac_shunt[0x0408 + 5] = 0x80;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&frac_shunt, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        let mut bad_rail = rom.clone();
        bad_rail[0x0809] = 0xff;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_rail, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::VoltRailTable)
        );
    }

    #[test]
    fn tesla_p40_absent_thermal_target_falls_back_to_default_while_1080ti_refuses() {
        let mut rom = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        // Case 1: Thermal Policy table pointer is 0 (absent).
        rom[0x200 + BIT_P_THERM_POLICY_PTR..0x200 + BIT_P_THERM_POLICY_PTR + 4].fill(0);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        let p40 = Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_TESLA_P40).unwrap();
        assert_eq!(p40.thermal_target_c, DEFAULT_THERMAL_TARGET_C);

        // Case 2: Thermal Policy header present with target_idx = 0xff ("N/A").
        let mut rom_na = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        rom_na[0x0704] = 0xff;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom_na, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        let p40_na = Boost3VbiosConfig::from_rom(&rom_na, GP102_BOOT0, PCI_ID_TESLA_P40).unwrap();
        assert_eq!(p40_na.thermal_target_c, DEFAULT_THERMAL_TARGET_C);

        // Case 3: Corrupt Thermal Policy header fails closed even on Tesla P40.
        let mut rom_corrupt = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        rom_corrupt[0x0700] = 0x20;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom_corrupt, GP102_BOOT0, PCI_ID_TESLA_P40),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
    }

    #[test]
    fn power_policy_clamps_rated_to_max_rated_and_rejects_invalid_envelope() {
        // Rated 270 W is capped to MAX_RATED_POWER_MW (250 W) while min/max stay 125 W / 300 W.
        let rom = make_synthetic_gp102_rom(0, 270_000, 84, 5);
        let cfg = Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_GTX_1080_TI).unwrap();
        assert_eq!(cfg.min_power_mw, 125_000);
        assert_eq!(cfg.rated_power_mw, 250_000);
        assert_eq!(cfg.max_power_mw, 300_000);

        // Rated above max (350 W > 300 W max) is refused.
        let bad = make_synthetic_gp102_rom(0, 350_000, 84, 5);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::PowerPolicyTable)
        );
    }
}
