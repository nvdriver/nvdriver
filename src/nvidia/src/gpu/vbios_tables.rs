//! Parsed VBIOS `BIT 'P'` tables used by the PMGR and VOLT board-object groups.
//!
//! The OEM reads these through the VBIOS object (`GPU+0x22e8`); this is the
//! Rust-side container for the same P[10] (power devices), P[15] (power
//! channels), and P[20] (VOLT devices) entries. The PROM offsets are supplied
//! by the caller; the parsers are the same ones the PMU tests use.

use crate::gpu::pmu_pmgr::{
    parse_vbios_pwr_channels, parse_vbios_pwr_devices, VbiosPwrChannel, VbiosPwrDevice,
};
use crate::gpu::pmu_volt::{parse_vbios_volt_devices, VbiosVoltDevice};

/// A board's parsed P[10]/P[15]/P[20] entries. All arrays are fixed-size and
/// the counts say how many entries are live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosTables {
    pub pwr_devices: [VbiosPwrDevice; 8],
    pub pwr_channels: [VbiosPwrChannel; 16],
    pub volt_devices: [VbiosVoltDevice; 4],
    pub pwr_device_count: usize,
    pub pwr_channel_count: usize,
    pub volt_device_count: usize,
}

impl VbiosTables {
    /// Parse the three tables. Missing or malformed tables simply contribute
    /// zero entries; the caller decides whether that is fatal for the group.
    pub fn parse(p10: &[u8], p15: &[u8], p20: &[u8]) -> Self {
        let mut pwr_devices = [VbiosPwrDevice {
            index: 0,
            dev_type: 0,
            i2c_dev_idx: 0,
            param0: 0,
        }; 8];
        let mut pwr_channels = [VbiosPwrChannel {
            index: 0,
            chan_type: 0,
            pwr_rail: 0,
            pwr_dev_idx: 0,
        }; 16];
        let mut volt_devices = [VbiosVoltDevice {
            index: 0,
            dev_type: 0,
            pwm_period_raw: 0,
            volt_step_uv: 0,
            min_uv: 0,
            max_uv: 0,
        }; 4];

        let pwr_device_count = parse_vbios_pwr_devices(p10, &mut pwr_devices);
        let pwr_channel_count = parse_vbios_pwr_channels(p15, &mut pwr_channels);
        let volt_device_count = parse_vbios_volt_devices(p20, &mut volt_devices);

        Self {
            pwr_devices,
            pwr_channels,
            volt_devices,
            pwr_device_count,
            pwr_channel_count,
            volt_device_count,
        }
    }

    /// Locate and parse the P[10]/P[15]/P[20] tables in a PROM image.
    ///
    /// The OEM reaches these through the VBIOS object (`GPU+0x22e8`), whose
    /// P[20] table on this board begins `10 0a 1c 04` at PROM `0x33a40` and
    /// whose P[10] table begins `20 08 15 07` at `0x32f9c` (88.00.48.00.02).
    /// The tables are found by the header validation the parsers already
    /// apply, so a different board layout is accepted only when its entries
    /// decode to plausible device types and voltage steps.
    pub fn from_rom(image: &[u8]) -> Self {
        let p20 = locate_volt_table(image);
        let anchor = p20.map(|table| table.offset);
        let p10 = locate_power_table(image, anchor);
        let p15 = locate_channel_table(image, anchor);
        let slice = |table: Option<Located>| match table {
            Some(table) => image.get(table.offset..table.end()).unwrap_or(&[]),
            None => &[],
        };
        Self::parse(slice(p10), slice(p15), slice(p20))
    }

    /// True when the board declares at least one VOLT device.
    pub const fn has_volt(&self) -> bool {
        self.volt_device_count != 0
    }

    /// True when the board declares at least one power device/channel pair.
    pub const fn has_power(&self) -> bool {
        self.pwr_device_count != 0 && self.pwr_channel_count != 0
    }
}

/// A table header accepted by the parser that will consume it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Located {
    offset: usize,
    header_bytes: usize,
    entry_bytes: usize,
    count: usize,
}

impl Located {
    fn end(self) -> usize {
        self.offset + self.header_bytes + self.entry_bytes * self.count
    }
}

/// `P[20]`: tag `0x1x`, 28-byte entries, a 5..20 mV step (`_nv013044rm`).
fn locate_volt_table(image: &[u8]) -> Option<Located> {
    let mut best: Option<(usize, Located)> = None;
    for offset in 0..image.len().saturating_sub(3) {
        if !(0x10..=0x1f).contains(&image[offset]) {
            continue;
        }
        let Some((active, table)) = validate_volt_table(image, offset) else {
            continue;
        };
        if best.is_none_or(|(current, _)| active > current) {
            best = Some((active, table));
        }
    }
    best.map(|(_, table)| table)
}

fn validate_volt_table(image: &[u8], offset: usize) -> Option<(usize, Located)> {
    let header_bytes = usize::from(*image.get(offset + 1)?);
    let entry_bytes = usize::from(*image.get(offset + 2)?);
    let count = usize::from(*image.get(offset + 3)?);
    if !(4..=64).contains(&header_bytes)
        || !(24..=64).contains(&entry_bytes)
        || !(1..=8).contains(&count)
    {
        return None;
    }
    let table = Located {
        offset,
        header_bytes,
        entry_bytes,
        count,
    };
    if table.end() > image.len() {
        return None;
    }
    let mut active = 0;
    for index in 0..count {
        let entry = offset + header_bytes + index * entry_bytes;
        let dev_type = image[entry];
        if dev_type == 0 || dev_type == 0xff {
            continue;
        }
        if dev_type > 3 {
            return None;
        }
        let step_uv = if entry_bytes >= 26 {
            u32::from(u16::from_le_bytes([image[entry + 24], image[entry + 25]]))
        } else {
            5_000
        };
        if !(500..=20_000).contains(&step_uv) {
            return None;
        }
        active += 1;
    }
    (active != 0).then_some((active, table))
}

/// `P[10]`: tag `0x2x`, 8+ byte entries with a device type and I2C index
/// (`parse_vbios_pwr_devices`). A P[15] table is rejected here because its
/// entry carries the rail at +1 and the device index at +14.
fn locate_power_table(image: &[u8], anchor: Option<usize>) -> Option<Located> {
    let mut best: Option<(usize, usize, Located)> = None; // (near, active, table)
    for offset in 0..image.len().saturating_sub(3) {
        if !(0x20..=0x2f).contains(&image[offset]) {
            continue;
        }
        let Some((active, table)) = validate_power_table(image, offset) else {
            continue;
        };
        let near = usize::from(anchor.is_none_or(|at| offset.abs_diff(at) <= 0x4000));
        if best.is_none_or(|(current_near, current_active, _)| {
            near > current_near || (near == current_near && active > current_active)
        }) {
            best = Some((near, active, table));
        }
    }
    best.map(|(_, _, table)| table)
}

fn validate_power_table(image: &[u8], offset: usize) -> Option<(usize, Located)> {
    let header_bytes = usize::from(*image.get(offset + 1)?);
    let entry_bytes = usize::from(*image.get(offset + 2)?);
    let count = usize::from(*image.get(offset + 3)?);
    if !(4..=64).contains(&header_bytes)
        || !(8..=64).contains(&entry_bytes)
        || !(1..=16).contains(&count)
    {
        return None;
    }
    let table = Located {
        offset,
        header_bytes,
        entry_bytes,
        count,
    };
    if table.end() > image.len() {
        return None;
    }
    let mut active = 0;
    for index in 0..count {
        let entry = offset + header_bytes + index * entry_bytes;
        let dev_type = image[entry];
        if dev_type == 0 || dev_type == 0xff {
            continue;
        }
        if dev_type > 8 || image[entry + 1] > 0x7f {
            return None;
        }
        active += 1;
    }
    (active != 0).then_some((active, table))
}

/// `P[15]`: tag `0x2x`, 16+ byte entries whose rail is at +1 and device index
/// at +14 (`parse_vbios_pwr_channels`). This board's 88.00.48.00.02 VBIOS has
/// no P[15] table, so this scans without mistaking its P[10] table for one.
fn locate_channel_table(image: &[u8], anchor: Option<usize>) -> Option<Located> {
    let mut best: Option<(usize, usize, Located)> = None;
    for offset in 0..image.len().saturating_sub(3) {
        if !(0x20..=0x2f).contains(&image[offset]) {
            continue;
        }
        let Some((active, table)) = validate_channel_table(image, offset) else {
            continue;
        };
        let near = usize::from(anchor.is_none_or(|at| offset.abs_diff(at) <= 0x4000));
        if best.is_none_or(|(current_near, current_active, _)| {
            near > current_near || (near == current_near && active > current_active)
        }) {
            best = Some((near, active, table));
        }
    }
    best.map(|(_, _, table)| table)
}

fn validate_channel_table(image: &[u8], offset: usize) -> Option<(usize, Located)> {
    let header_bytes = usize::from(*image.get(offset + 1)?);
    let entry_bytes = usize::from(*image.get(offset + 2)?);
    let count = usize::from(*image.get(offset + 3)?);
    if !(4..=64).contains(&header_bytes)
        || !(16..=64).contains(&entry_bytes)
        || !(1..=16).contains(&count)
    {
        return None;
    }
    let table = Located {
        offset,
        header_bytes,
        entry_bytes,
        count,
    };
    if table.end() > image.len() {
        return None;
    }
    let mut active = 0;
    for index in 0..count {
        let entry = offset + header_bytes + index * entry_bytes;
        let chan_type = image[entry];
        if chan_type == 0 || chan_type == 0xff {
            continue;
        }
        let rail = image[entry + 1];
        let dev_idx = image[entry + 14];
        if chan_type > 8 || rail > 8 || dev_idx == 0 || dev_idx > 8 {
            return None;
        }
        active += 1;
    }
    (active != 0).then_some((active, table))
}

/// The clock-policy tables the OEM driver reads from VBIOS `P+0x00`
/// (Performance) and `P+0x38` (Base Clock/P-State).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosClocks {
    pub performance_max_mhz: u32,
    pub pstate_gpc_mhz: u32,
    pub pstate_xbar_mhz: u32,
    pub pstate_gpc_r1_mhz: u32,
    pub pstate_sys_mhz: u32,
}

/// Parse the Performance and Base Clock/P-State tables from a PROM image.
/// The Performance table's last row carries the stock maximum in its third
/// `u16` (`MHz / 4`); P-State rows 0..3 carry GPC header, XBAR, GPC R1 and
/// SYS with the frequency in the low 15 bits. Locations are found by their
/// headers and plausibility, not by fixed PROM offsets.
pub fn parse_clocks(image: &[u8]) -> Option<VbiosClocks> {
    for offset in 0..image.len().saturating_sub(6) {
        if image[offset] != 0x50 {
            continue;
        }
        let Some((performance_max_mhz, end)) = validate_performance(image, offset) else {
            continue;
        };
        let Some(pstate) = locate_pstate(image, end) else {
            continue;
        };
        return Some(VbiosClocks {
            performance_max_mhz,
            pstate_gpc_mhz: pstate[0],
            pstate_xbar_mhz: pstate[1],
            pstate_gpc_r1_mhz: pstate[2],
            pstate_sys_mhz: pstate[3],
        });
    }
    None
}

fn validate_performance(image: &[u8], offset: usize) -> Option<(u32, usize)> {
    let header = usize::from(*image.get(offset + 1)?);
    let entry = usize::from(*image.get(offset + 2)?);
    let count = usize::from(*image.get(offset + 3)?);
    let sub_size = usize::from(*image.get(offset + 4)?);
    let sub_count = usize::from(*image.get(offset + 5)?);
    if !(4..=32).contains(&header)
        || !(1..=16).contains(&entry)
        || !(1..=16).contains(&count)
        || !(1..=16).contains(&sub_size)
        || !(1..=16).contains(&sub_count)
    {
        return None;
    }
    let stride = entry.checked_add(sub_size.checked_mul(sub_count)?)?;
    if stride == 0 || stride > 256 {
        return None;
    }
    let last = offset
        .checked_add(header)?
        .checked_add(count.saturating_sub(1).checked_mul(stride)?)?;
    let third = last.checked_add(entry)?.checked_add(4)?;
    let value = u16::from_le_bytes([*image.get(third)?, *image.get(third + 1)?]);
    let max_mhz = u32::from(value) * 4;
    if !(200..=4000).contains(&max_mhz) {
        return None;
    }
    let end = last.checked_add(entry)?.checked_add(6)?;
    (end <= image.len()).then_some((max_mhz, end))
}

fn locate_pstate(image: &[u8], after: usize) -> Option<[u32; 4]> {
    let limit = after
        .saturating_add(0x100)
        .min(image.len().saturating_sub(6));
    for offset in after..limit {
        if image[offset] != 0x20 {
            continue;
        }
        let header = usize::from(*image.get(offset + 1)?);
        let entry = usize::from(*image.get(offset + 2)?);
        let count = usize::from(*image.get(offset + 3)?);
        let sub_size = usize::from(*image.get(offset + 4)?);
        let sub_count = usize::from(*image.get(offset + 5)?);
        if !(4..=64).contains(&header)
            || entry > 16
            || !(4..=16).contains(&count)
            || !(2..=16).contains(&sub_size)
            || !(1..=16).contains(&sub_count)
        {
            continue;
        }
        let stride = entry.checked_add(sub_size.checked_mul(sub_count)?)?;
        if stride == 0 || stride > 256 {
            continue;
        }
        let end = offset
            .checked_add(header)?
            .checked_add(count.checked_mul(stride)?)?;
        if end > image.len() {
            continue;
        }
        let mut clocks = [0u32; 4];
        let mut valid = true;
        for (index, clock) in clocks.iter_mut().enumerate() {
            let Some(row) = offset
                .checked_add(header)
                .and_then(|v| v.checked_add(index.checked_mul(stride)?))
            else {
                valid = false;
                break;
            };
            let Some(sub) = row.checked_add(entry) else {
                valid = false;
                break;
            };
            let Some(bytes) = image.get(sub..sub + 4) else {
                valid = false;
                break;
            };
            let raw = u16::from_le_bytes([bytes[0], bytes[1]]);
            let mhz = u32::from(raw & 0x7fff);
            if !(100..=2500).contains(&mhz) {
                valid = false;
                break;
            }
            *clock = mhz;
        }
        if valid {
            return Some(clocks);
        }
    }
    None
}

/// One VFE equation as stored in the 24-byte V100 layout:
/// `type, var, next, min, max, constant, slope, curvature, output`.
///
/// `type` is the equation kind (1 = quadratic on `var`, 2 = min/max,
/// 3 = compare, 4/7 = the other reviewed kinds), `next` is the following
/// equation (255 = none), and `output` is 1 for MHz or 2 for µV. The
/// equation is `clamp(min, max, constant + slope*x + curvature*x²)` on
/// the variable `var`. The floats stay as raw bits: the kernel must not
/// evaluate f32 arithmetic (the module gate bans x87/SIMD).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VfeEquation {
    pub kind: u8,
    pub var: u8,
    pub next: u8,
    pub min_bits: u32,
    pub max_bits: u32,
    pub constant_bits: u32,
    pub slope_bits: u32,
    pub curvature_bits: u32,
    pub output: u8,
}

/// Where the VFE variable and equation tables live in the PROM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VfeLayout {
    pub header_offset: usize,
    pub variables_offset: usize,
    pub equations_offset: usize,
    pub var_size: usize,
    pub var_count: usize,
    pub entry_size: usize,
    pub equation_count: usize,
}

impl VfeLayout {
    pub fn equation(&self, image: &[u8], index: usize) -> Option<VfeEquation> {
        if index >= self.equation_count {
            return None;
        }
        let at = self
            .equations_offset
            .checked_add(index.checked_mul(self.entry_size)?)?;
        let entry = image.get(at..at.checked_add(self.entry_size)?)?;
        if entry.len() < 24 {
            return None;
        }
        let word = |offset: usize| {
            u32::from_le_bytes([
                entry[offset],
                entry[offset + 1],
                entry[offset + 2],
                entry[offset + 3],
            ])
        };
        Some(VfeEquation {
            kind: entry[0],
            var: entry[1],
            next: entry[2],
            min_bits: word(3),
            max_bits: word(7),
            constant_bits: word(11),
            slope_bits: word(15),
            curvature_bits: word(19),
            output: entry[23],
        })
    }
}

/// Locate the VFE header (`0x30`, header 7) and the equation table. On the
/// V100 the header is followed by 15 25-byte variables and the 24-byte
/// equations; the 1912.0 MHz clamp is the constant field (offset +11) of
/// equation 14, which fixes the otherwise ambiguous table base.
pub fn locate_vfe(image: &[u8]) -> Option<VfeLayout> {
    const CLAMP_BITS: u32 = 1912.0f32.to_bits();
    for offset in 0..image.len().saturating_sub(6) {
        if image[offset] != 0x30 {
            continue;
        }
        let header_size = usize::from(image[offset + 1]);
        let var_size = usize::from(image[offset + 2]);
        let var_count = usize::from(image[offset + 3]);
        let entry_size = usize::from(image[offset + 4]);
        let equation_count = usize::from(image[offset + 5]);
        if !(4..=32).contains(&header_size)
            || !(8..=64).contains(&var_size)
            || !(1..=64).contains(&var_count)
            || !(16..=64).contains(&entry_size)
            || !(1..=256).contains(&equation_count)
            || entry_size < 24
        {
            continue;
        }
        let Some(variables_offset) = offset.checked_add(header_size) else {
            continue;
        };
        let Some(var_bytes) = var_size.checked_mul(var_count) else {
            continue;
        };
        let Some(equations_offset) = variables_offset.checked_add(var_bytes) else {
            continue;
        };
        let Some(equation_bytes) = entry_size.checked_mul(equation_count) else {
            continue;
        };
        let Some(end) = equations_offset.checked_add(equation_bytes) else {
            continue;
        };
        if end > image.len() {
            continue;
        }
        let Some(clamp_at) = equations_offset
            .checked_add(14 * entry_size)
            .and_then(|v| v.checked_add(11))
        else {
            continue;
        };
        let Some(bytes) = image.get(clamp_at..clamp_at + 4) else {
            continue;
        };
        if u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) != CLAMP_BITS {
            continue;
        }
        return Some(VfeLayout {
            header_offset: offset,
            variables_offset,
            equations_offset,
            var_size,
            var_count,
            entry_size,
            equation_count,
        });
    }
    None
}

/// One entry of the VBIOS 1.x clock-programming table. A master entry names a
/// clock source, its maximum frequency and one VF entry per voltage rail. On
/// GV100 the GPC program is the FLL/ratio master (`freq_max_mhz = 1912`,
/// `vfe_idx = 9`, slave ratios 95/93/90 %); the 877 MHz entry is HBM and binds
/// `vfe_idx = 41`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockProgram {
    pub flags: u8,
    pub freq_max_mhz: u16,
    pub source: u8,
    pub slave_domains: [u8; 4],
    pub slave_values: [u16; 4],
    pub vfe_idx: u8,
}

impl ClockProgram {
    /// 0 = master/ratio, 1 = master/table, 2 = slave, 0xf = disabled.
    pub fn kind(&self) -> u8 {
        self.flags & 0x0f
    }

    pub fn is_master(&self) -> bool {
        matches!(self.kind(), 0 | 1)
    }
}

/// Where the 1.x clock-programming table lives in the PROM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockProgramLayout {
    pub header_offset: usize,
    pub header_size: usize,
    pub entry_size: usize,
    pub entry_count: usize,
    pub slave_entry_size: usize,
    pub slave_entry_count: usize,
    pub vf_entry_size: usize,
    pub vf_entry_count: usize,
}

impl ClockProgramLayout {
    fn stride(&self) -> Option<usize> {
        self.entry_size
            .checked_add(self.slave_entry_count.checked_mul(self.slave_entry_size)?)?
            .checked_add(self.vf_entry_count.checked_mul(self.vf_entry_size)?)
    }

    pub fn entry(&self, image: &[u8], index: usize) -> Option<ClockProgram> {
        if index >= self.entry_count {
            return None;
        }
        let stride = self.stride()?;
        let at = self
            .header_offset
            .checked_add(self.header_size)?
            .checked_add(index.checked_mul(stride)?)?;
        let entry = image.get(at..at.checked_add(self.entry_size)?)?;
        if entry.len() < 3 {
            return None;
        }
        let mut slave_domains = [0u8; 4];
        let mut slave_values = [0u16; 4];
        for j in 0..self.slave_entry_count.min(4) {
            let s = at
                .checked_add(self.entry_size)?
                .checked_add(j.checked_mul(self.slave_entry_size)?)?;
            let slave = image.get(s..s.checked_add(self.slave_entry_size)?)?;
            if slave.len() < 3 {
                return None;
            }
            slave_domains[j] = slave[0];
            slave_values[j] = u16::from_le_bytes([slave[1], slave[2]]);
        }
        let vf_at = at
            .checked_add(self.entry_size)?
            .checked_add(self.slave_entry_count.checked_mul(self.slave_entry_size)?)?;
        let vf = image.get(vf_at..vf_at.checked_add(self.vf_entry_size)?)?;
        Some(ClockProgram {
            flags: entry[0],
            freq_max_mhz: u16::from_le_bytes([entry[1], entry[2]]),
            source: (entry[0] >> 4) & 0x07,
            slave_domains,
            slave_values,
            vfe_idx: vf[0],
        })
    }
}

/// Locate the 1.x clock-programming table: version `0x10`, 8-byte header,
/// 13-byte master entries, 3-byte slaves and 2-byte VF entries. V100 has 23
/// entries at `0x7e18`; four masters carry a VFE root (24/28/32/41) and the
/// FLL GPC master carries root 9.
pub fn locate_clock_programs(image: &[u8]) -> Option<ClockProgramLayout> {
    for offset in 0..image.len().saturating_sub(7) {
        if image[offset] != 0x10 {
            continue;
        }
        let header_size = usize::from(image[offset + 1]);
        let entry_size = usize::from(image[offset + 2]);
        let entry_count = usize::from(image[offset + 3]);
        let slave_entry_size = usize::from(image[offset + 4]);
        let slave_entry_count = usize::from(image[offset + 5]);
        let vf_entry_size = usize::from(image[offset + 6]);
        let vf_entry_count = usize::from(image[offset + 7]);
        if header_size != 8
            || !(5..=13).contains(&entry_size)
            || !(1..=32).contains(&entry_count)
            || slave_entry_size != 3
            || !(1..=8).contains(&slave_entry_count)
            || !(1..=2).contains(&vf_entry_size)
            || !(1..=8).contains(&vf_entry_count)
        {
            continue;
        }
        let layout = ClockProgramLayout {
            header_offset: offset,
            header_size,
            entry_size,
            entry_count,
            slave_entry_size,
            slave_entry_count,
            vf_entry_size,
            vf_entry_count,
        };
        let Some(stride) = layout.stride() else {
            continue;
        };
        let Some(end) = offset
            .checked_add(header_size)
            .and_then(|v| v.checked_add(entry_count.checked_mul(stride)?))
        else {
            continue;
        };
        if end > image.len() {
            continue;
        }
        // Require at least one enabled master with a clock and a VFE root.
        let plausible = (0..entry_count).any(|i| {
            layout.entry(image, i).is_some_and(|e| {
                e.is_master() && (100..=3000).contains(&e.freq_max_mhz) && e.vfe_idx != 0xff
            })
        });
        if plausible {
            return Some(layout);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn volt_fixture() -> [u8; 10 + 2 * 28] {
        let mut tbl = [0u8; 10 + 2 * 28];
        tbl[..10].copy_from_slice(&[0x10, 0x0a, 0x1c, 0x02, 0xff, 0xff, 0x01, 0xe0, 0x01, 0x00]);
        for (i, step) in [5_000u16, 6_250].into_iter().enumerate() {
            let e = 10 + i * 28;
            tbl[e] = 0x01;
            tbl[e + 24..e + 26].copy_from_slice(&step.to_le_bytes());
        }
        tbl
    }

    #[test]
    fn parses_volt_table_and_ignores_empty_power_tables() {
        let p20 = volt_fixture();
        let tables = VbiosTables::parse(&[], &[], &p20);
        assert_eq!(tables.volt_device_count, 2);
        assert_eq!(tables.pwr_device_count, 0);
        assert_eq!(tables.pwr_channel_count, 0);
        assert!(tables.has_volt());
        assert!(!tables.has_power());
        assert_eq!(tables.volt_devices[1].volt_step_uv, 6_250);
    }

    #[test]
    fn malformed_tables_contribute_nothing() {
        let tables = VbiosTables::parse(&[0u8; 3], &[0xff; 8], &[0u8; 4]);
        assert_eq!(tables.volt_device_count, 0);
        assert_eq!(tables.pwr_device_count, 0);
        assert_eq!(tables.pwr_channel_count, 0);
        assert!(!tables.has_volt());
        assert!(!tables.has_power());
    }

    /// P[10] at PROM `0x32f9c` and P[20] at `0x33a40` of the real
    /// 88.00.48.00.02 V100-PCIE-32GB image (sha256 `df2063e9...`).
    const P10_FIXTURE: [u8; 155] = [
        0x20, 0x08, 0x15, 0x07, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x05,
        0x00, 0x05, 0x00, 0x05, 0x07, 0x74, 0x00, 0x00, 0xcb, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x01, 0x01, 0x00, 0x00, 0x00, 0x05, 0x00, 0xff, 0x00, 0xff, 0x07, 0x74, 0x00, 0x00, 0xcb,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x05, 0x00, 0x00,
        0x00, 0x20, 0x4e, 0x00, 0x00, 0x00, 0x00, 0x98, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
        0x09, 0x01, 0x00, 0x00, 0x0f, 0x3f, 0x00, 0x00, 0x00, 0xff, 0x00, 0x02, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    const P20_FIXTURE: [u8; 122] = [
        0x10, 0x0a, 0x1c, 0x04, 0xff, 0xff, 0x01, 0xe0, 0x01, 0x00, 0x01, 0x00, 0x60, 0x0a, 0x60,
        0x0a, 0x60, 0x0a, 0xc8, 0x00, 0x13, 0x40, 0xff, 0xff, 0xff, 0x7f, 0x20, 0x00, 0x00, 0x00,
        0xe0, 0xff, 0xa0, 0xff, 0x88, 0x13, 0x00, 0x00, 0x01, 0x1c, 0xa0, 0x0a, 0xa0, 0x0a, 0xa0,
        0x0a, 0x64, 0x00, 0x13, 0x40, 0xff, 0xff, 0xff, 0x7f, 0x20, 0x00, 0x00, 0x00, 0xe0, 0xff,
        0x61, 0xff, 0x88, 0x13, 0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];

    fn rom_image() -> [u8; 1024] {
        let mut image = [0u8; 1024];
        image[0x40..0x40 + P10_FIXTURE.len()].copy_from_slice(&P10_FIXTURE);
        image[0x200..0x200 + P20_FIXTURE.len()].copy_from_slice(&P20_FIXTURE);
        image
    }

    #[test]
    fn from_rom_finds_the_real_p10_and_p20_tables() {
        let tables = VbiosTables::from_rom(&rom_image());
        assert_eq!(tables.volt_device_count, 2);
        assert_eq!(tables.pwr_device_count, 4);
        assert_eq!(tables.pwr_channel_count, 0);
        assert!(tables.has_volt());
        assert!(!tables.has_power());
        assert_eq!(tables.volt_devices[0].volt_step_uv, 5_000);
        assert_eq!(tables.volt_devices[1].volt_step_uv, 5_000);
        assert_eq!(tables.pwr_devices[0].dev_type, 1);
        assert_eq!(tables.pwr_devices[3].dev_type, 2);
        assert_eq!(tables.pwr_devices[3].i2c_dev_idx, 9);
        assert_eq!(tables.pwr_devices[3].param0, 0x0f00_0001);
    }

    #[test]
    fn from_rom_without_tables_is_empty() {
        let tables = VbiosTables::from_rom(&[]);
        assert_eq!(tables.volt_device_count, 0);
        assert_eq!(tables.pwr_device_count, 0);
        assert_eq!(tables.pwr_channel_count, 0);
        assert!(!tables.has_volt());
        assert!(!tables.has_power());
    }

    #[test]
    fn from_rom_ignores_an_implausible_volt_table() {
        let mut image = rom_image();
        // A decoy tag 0x10 with a zero step must not beat the real table.
        image[0x300..0x33a].fill(0);
        image[0x300] = 0x10;
        image[0x301] = 10;
        image[0x302] = 28;
        image[0x303] = 1;
        image[0x30a] = 1;
        let tables = VbiosTables::from_rom(&image);
        assert_eq!(tables.volt_device_count, 2);
        assert_eq!(tables.volt_devices[0].volt_step_uv, 5_000);
    }

    fn clocks_fixture() -> [u8; 0x400] {
        // Performance at 0x40 with the real PCIe-32GB header values:
        // hs=10, entry=3, rows=4, sub=6x10, stride=63; last row max 345
        // (1380 MHz). P-State follows after the real 54-byte gap:
        // hs=18, entry=1, rows=10, sub=4x10, stride=41.
        let mut image = [0u8; 0x400];
        let q = 0x40usize;
        image[q..q + 6].copy_from_slice(&[0x50, 10, 3, 4, 6, 10]);
        let last = q + 10 + 3 * 63;
        image[last + 3 + 4..last + 3 + 6].copy_from_slice(&345u16.to_le_bytes());
        let p = last + 3 + 6 + 0x36;
        image[p..p + 6].copy_from_slice(&[0x20, 18, 1, 10, 4, 10]);
        for (index, mhz) in [1230u16, 1380, 1230, 1380].into_iter().enumerate() {
            let row = p + 18 + index * 41;
            let raw = if index % 2 == 0 { mhz | 0x8000 } else { mhz };
            image[row + 1..row + 3].copy_from_slice(&raw.to_le_bytes());
        }
        image
    }

    #[test]
    fn parses_the_real_performance_and_pstate_values() {
        let clocks = parse_clocks(&clocks_fixture()).expect("clocks must parse");
        assert_eq!(clocks.performance_max_mhz, 1380);
        assert_eq!(clocks.pstate_gpc_mhz, 1230);
        assert_eq!(clocks.pstate_xbar_mhz, 1380);
        assert_eq!(clocks.pstate_gpc_r1_mhz, 1230);
        assert_eq!(clocks.pstate_sys_mhz, 1380);
    }

    #[test]
    fn malformed_clocks_contribute_nothing() {
        assert_eq!(parse_clocks(&[]), None);
        assert_eq!(parse_clocks(&[0u8; 64]), None);
        let mut image = clocks_fixture();
        image[0x40 + 1] = 0; // header size 0
        assert_eq!(parse_clocks(&image), None);
    }

    #[test]
    #[ignore]
    fn parses_the_real_rom_when_nv_rs_vbios_rom_is_set() {
        let Ok(path) = std::env::var("NV_RS_VBIOS_ROM") else {
            return;
        };
        let image = std::fs::read(path).expect("rom");
        let clocks = parse_clocks(&image).expect("real ROM clocks");
        assert_eq!(clocks.performance_max_mhz, 1380);
        assert_eq!(clocks.pstate_gpc_mhz, 1230);
        assert_eq!(clocks.pstate_xbar_mhz, 1380);
        assert_eq!(clocks.pstate_gpc_r1_mhz, 1230);
        assert_eq!(clocks.pstate_sys_mhz, 1380);
    }

    #[test]
    fn p0_targets_match_the_pcie_vbios_entries() {
        use crate::gpu::gv100_p0_boost::{ndiv_to_khz, P0_SYS_NDIV, P0_XBAR_NDIV, STOCK_GPC_NDIV};
        let clocks = parse_clocks(&clocks_fixture()).expect("clocks must parse");
        assert_eq!(ndiv_to_khz(P0_XBAR_NDIV) / 1000, clocks.pstate_xbar_mhz);
        assert_eq!(ndiv_to_khz(P0_SYS_NDIV) / 1000, clocks.pstate_sys_mhz);
        assert_eq!(
            ndiv_to_khz(STOCK_GPC_NDIV) / 1000,
            clocks.performance_max_mhz
        );
    }

    fn vfe_fixture() -> [u8; 0x1000] {
        let mut image = [0u8; 0x1000];
        let header = 0x40usize;
        image[header..header + 6].copy_from_slice(&[0x30, 7, 25, 15, 24, 150]);
        let variables = header + 7;
        let base = variables + 25 * 15;
        // Slot 0: quadratic on variable 14, µV output, the real voltage curve.
        let slot0 = base;
        image[slot0..slot0 + 3].copy_from_slice(&[1, 14, 0xff]);
        for (offset, value) in [
            (3usize, 1_025_000.0f32),
            (7, 1_068_750.0),
            (11, 1_139_843.8),
            (15, -1_093.75),
            (19, 0.0),
        ] {
            image[slot0 + offset..slot0 + offset + 4]
                .copy_from_slice(&value.to_bits().to_le_bytes());
        }
        image[slot0 + 23] = 2;
        // Slot 14: constant MHz 1912 clamp, unclamped min/max.
        let slot14 = base + 14 * 24;
        image[slot14..slot14 + 3].copy_from_slice(&[1, 0, 0xff]);
        for (offset, value) in [
            (3usize, -f32::MAX),
            (7, f32::MAX),
            (11, 1912.0),
            (15, 0.0),
            (19, 0.0),
        ] {
            image[slot14 + offset..slot14 + offset + 4]
                .copy_from_slice(&value.to_bits().to_le_bytes());
        }
        image[slot14 + 23] = 1;
        image
    }

    #[test]
    fn locates_the_vfe_and_reads_the_clamp_and_voltage_equations() {
        let image = vfe_fixture();
        let layout = locate_vfe(&image).expect("VFE layout");
        assert_eq!(layout.equation_count, 150);
        assert_eq!(layout.entry_size, 24);
        let clamp = layout.equation(&image, 14).expect("slot 14");
        assert_eq!(
            (clamp.kind, clamp.var, clamp.next, clamp.output),
            (1, 0, 0xff, 1)
        );
        assert_eq!(clamp.min_bits, (-f32::MAX).to_bits());
        assert_eq!(clamp.max_bits, f32::MAX.to_bits());
        assert_eq!(clamp.constant_bits, 1912.0f32.to_bits());
        let voltage = layout.equation(&image, 0).expect("slot 0");
        assert_eq!(
            (voltage.kind, voltage.var, voltage.next, voltage.output),
            (1, 14, 0xff, 2)
        );
        assert_eq!(voltage.min_bits, 1_025_000.0f32.to_bits());
        assert_eq!(voltage.max_bits, 1_068_750.0f32.to_bits());
        assert_eq!(voltage.constant_bits, 1_139_843.8f32.to_bits());
        assert_eq!(voltage.slope_bits, (-1_093.75f32).to_bits());
    }

    #[test]
    fn vfe_search_rejects_short_or_unmarked_images() {
        assert_eq!(locate_vfe(&[]), None);
        assert_eq!(locate_vfe(&[0u8; 32]), None);
        let mut image = vfe_fixture();
        let clamp = locate_vfe(&image).expect("layout").equations_offset + 14 * 24 + 11;
        image[clamp] ^= 0xff;
        assert_eq!(locate_vfe(&image), None);
    }

    #[test]
    #[ignore]
    fn parses_the_real_vfe_when_nv_rs_vbios_rom_is_set() {
        let Ok(path) = std::env::var("NV_RS_VBIOS_ROM") else {
            return;
        };
        let image = std::fs::read(path).expect("rom");
        let vfe = locate_vfe(&image).expect("real ROM VFE");
        assert_eq!(vfe.header_offset, 0x3200e);
        assert_eq!(vfe.equations_offset, 0x3218c);
        assert_eq!(vfe.equation_count, 150);
        let clamp = vfe.equation(&image, 14).expect("slot 14");
        assert_eq!(
            (clamp.kind, clamp.var, clamp.next, clamp.output),
            (1, 0, 0xff, 1)
        );
        assert_eq!(clamp.constant_bits, 1912.0f32.to_bits());
        let voltage = vfe.equation(&image, 0).expect("slot 0");
        assert_eq!(
            (voltage.kind, voltage.var, voltage.next, voltage.output),
            (1, 14, 0xff, 2)
        );
        assert_eq!(voltage.min_bits, 1_025_000.0f32.to_bits());
        assert_eq!(voltage.max_bits, 1_068_750.0f32.to_bits());
        assert_eq!(voltage.constant_bits, 1_139_843.8f32.to_bits());
        assert_eq!(voltage.slope_bits, (-1_093.75f32).to_bits());
    }

    /// One master entry: GPC FLL/ratio, 1912 MHz max, slaves 1/3/5 at 95/93/90 %,
    /// VF root 9.
    fn clock_fixture() -> [u8; 8 + 27] {
        let mut table = [0u8; 8 + 27];
        table[..8].copy_from_slice(&[0x10, 0x08, 0x0d, 0x01, 0x03, 0x04, 0x02, 0x01]);
        let entry = &mut table[8..];
        entry[0] = 0x20; // master/ratio, source FLL
        entry[1..3].copy_from_slice(&1912u16.to_le_bytes());
        for (j, (domain, value)) in [(1u8, 95u16), (3, 93), (5, 90), (0xff, 0)]
            .into_iter()
            .enumerate()
        {
            entry[13 + j * 3] = domain;
            entry[14 + j * 3..16 + j * 3].copy_from_slice(&value.to_le_bytes());
        }
        entry[25] = 9;
        entry[26] = 40;
        table
    }

    #[test]
    fn locates_clock_programs_and_reads_the_gpc_root() {
        let image = clock_fixture();
        let layout = locate_clock_programs(&image).expect("layout");
        assert_eq!(layout.header_offset, 0);
        assert_eq!(layout.entry_count, 1);
        let gpc = layout.entry(&image, 0).expect("entry");
        assert_eq!(gpc.kind(), 0);
        assert!(gpc.is_master());
        assert_eq!(gpc.freq_max_mhz, 1912);
        assert_eq!(gpc.source, 2);
        assert_eq!(&gpc.slave_domains[..3], &[1, 3, 5]);
        assert_eq!(&gpc.slave_values[..3], &[95, 93, 90]);
        assert_eq!(gpc.vfe_idx, 9);
        assert_eq!(layout.entry(&image, 1), None);
    }

    #[test]
    #[ignore]
    fn parses_the_real_clock_programs_when_nv_rs_vbios_rom_is_set() {
        let Ok(path) = std::env::var("NV_RS_VBIOS_ROM") else {
            return;
        };
        let image = std::fs::read(path).expect("rom");
        let layout = locate_clock_programs(&image).expect("real ROM clock programs");
        assert_eq!(layout.header_offset, 0x7e18);
        assert_eq!(layout.entry_count, 23);
        for (index, fmax, vfe) in [
            (0u8, 810u16, 24u8),
            (1, 1080, 28),
            (2, 1325, 32),
            (3, 877, 41),
            (4, 1912, 9),
        ] {
            let entry = layout.entry(&image, usize::from(index)).expect("entry");
            assert_eq!((entry.freq_max_mhz, entry.vfe_idx), (fmax, vfe));
        }
        let gpc = layout.entry(&image, 4).expect("GPC");
        assert_eq!((gpc.kind(), gpc.source), (0, 2));
        assert_eq!(&gpc.slave_domains[..3], &[1, 3, 5]);
        assert_eq!(&gpc.slave_values[..3], &[95, 93, 90]);
    }
}
