//! GV100 UNIT_CLK wire formats from the 580.178.04 RM and Falcon, verified
//! against the NVD-450 reference encoder and NVD-445 super-surface captures.

use crate::le::{get, idx};

use super::gv100_pmu_tables::pmu_rom_offset;
use super::pmu_pmgr::write_boardobjgrp_e32_header;
use super::pmu_surface_size::GV100_SUPER_SURFACE_BYTES;
use super::rom_bit::{self, BitTokenId};

pub const UNIT_CLK: u8 = 0x0d;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ClkGroup {
    Domain = 0x01,
    Prog = 0x02,
    Adc = 0x03,
    Nafll = 0x04,
    VfPoint = 0x05,
    FreqController = 0x06,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClkWindow {
    pub offset: usize,
    pub header: usize,
    pub entry: usize,
    pub len: usize,
}

impl ClkWindow {
    const fn new(offset: usize, header: usize, entry: usize, len: usize) -> Self {
        assert!(len >= header && (len - header).is_multiple_of(entry));
        assert!((offset + len) as u64 <= GV100_SUPER_SURFACE_BYTES);
        Self {
            offset,
            header,
            entry,
            len,
        }
    }

    pub fn range(self) -> core::ops::Range<usize> {
        self.offset..self.offset + self.len
    }
}

const DOMAIN_SET: ClkWindow = ClkWindow::new(0x079d30, 0x70, 0x190, 0x3270);
const PROG_SET: ClkWindow = ClkWindow::new(0x07f3f0, 0x30, 0xb0, 0xaf80);
const ADC_SET: ClkWindow = ClkWindow::new(0x079500, 0x30, 0x40, 0x0830);
const NAFLL_SET: ClkWindow = ClkWindow::new(0x07ebc0, 0x30, 0x40, 0x0830);
const VF_SET: ClkWindow = ClkWindow::new(0x08a370, 0x110, 0x20, 0x10110);
const FC_SET: ClkWindow = ClkWindow::new(0x07cfa0, 0x20, 0xe0, 0x1c20);

const PROG_STATUS: ClkWindow = ClkWindow::new(0x159280, 0x30, 0x10, 0x1020);
const ADC_STATUS: ClkWindow = ClkWindow::new(0x0aabc0, 0x10, 0x30, 0x0610);
const NAFLL_STATUS: ClkWindow = ClkWindow::new(0x0ac840, 0x10, 0x620, 0xc410);
// The RM registers space for 2,048 wire entries. Falcon limits the E512
// group to 512 object slots.
const VF_STATUS: ClkWindow = ClkWindow::new(0x0b8c50, 0x110, 0xa0, 0x50110);
const FC_STATUS: ClkWindow = ClkWindow::new(0x0ab1d0, 0x70, 0xb0, 0x1670);

const DOMAIN_STATUS_OFFSET: usize = 0x27a0c0;
const _: () = assert!(DOMAIN_STATUS_OFFSET as u64 >= GV100_SUPER_SURFACE_BYTES);

impl ClkGroup {
    pub const ALL: [Self; 6] = [
        Self::Domain,
        Self::Prog,
        Self::Adc,
        Self::Nafll,
        Self::VfPoint,
        Self::FreqController,
    ];

    pub const fn set_window(self) -> ClkWindow {
        match self {
            Self::Domain => DOMAIN_SET,
            Self::Prog => PROG_SET,
            Self::Adc => ADC_SET,
            Self::Nafll => NAFLL_SET,
            Self::VfPoint => VF_SET,
            Self::FreqController => FC_SET,
        }
    }

    /// CLK_DOMAIN GET_STATUS is unavailable. Falcon targets 0x27a0c0, beyond
    /// the GV100 super-surface allocation.
    pub const fn status_window(self) -> Option<ClkWindow> {
        match self {
            Self::Domain => None,
            Self::Prog => Some(PROG_STATUS),
            Self::Adc => Some(ADC_STATUS),
            Self::Nafll => Some(NAFLL_STATUS),
            Self::VfPoint => Some(VF_STATUS),
            Self::FreqController => Some(FC_STATUS),
        }
    }
}

const DOMAIN_META: [(u8, u32, bool); 10] = [
    (0x01, 0x000001, true),  // GPC
    (0x02, 0x000002, true),  // XBAR
    (0x05, 0x000010, false), // MCLK
    (0x03, 0x000004, true),  // SYS
    (0x04, 0x000008, false), // HUB
    (0x14, 0x100000, true),  // NVD
    (0x13, 0x080000, false), // PWR
    (0x07, 0x000040, false), // DISP
    (0x1a, 0x200000, false), // HOST
    (0x06, 0x000020, false), // PCIEGEN
];

pub const ADC_COUNT: usize = 7;
const NAFLL_COUNT: usize = 9;
pub const GPC_VF_POINTS: usize = 128;
const VF_COUNT: usize = GPC_VF_POINTS + 4;
const LUT_MIN_UV: u32 = 450_000;
const LUT_STEP_UV: u32 = 6_250;

const DOMAIN_COUNT: u8 = DOMAIN_META.len() as u8;
const PROG_COUNT: u8 = 23;
const PROG_SLAVE_COUNT: usize = 4;
const PROG_SLAVE_BYTES: usize = 3;
const PROG_BASE_BYTES: usize = 13;
const PROG_VF_OFFSET: usize = PROG_BASE_BYTES + PROG_SLAVE_COUNT * PROG_SLAVE_BYTES;

// Sized borrows keep the parsed five-table view small enough to return in
// scalar loads and stores in the kernel build.
struct ClockTable<'a, const HEADER: usize, const STRIDE: usize, const LEN: usize>(&'a [u8; LEN]);

type DomainTable<'a> = ClockTable<'a, 7, 9, { 7 + 9 * DOMAIN_COUNT as usize }>;
type ProgTable<'a> =
    ClockTable<'a, 8, { PROG_VF_OFFSET + 2 }, { 8 + (PROG_VF_OFFSET + 2) * PROG_COUNT as usize }>;
type NafllTable<'a> = ClockTable<'a, 6, 15, { 6 + 15 * 10 }>;
type AdcTable<'a> = ClockTable<'a, 9, 3, { 9 + 3 * 9 }>;
type ControllerTable<'a> = ClockTable<'a, 7, 42, { 7 + 42 * 10 }>;

impl<'a, const HEADER: usize, const STRIDE: usize, const LEN: usize>
    ClockTable<'a, HEADER, STRIDE, LEN>
{
    fn parse(table: &'a [u8], shape: [u8; 4], extension: &[u8]) -> Option<Self> {
        let bytes = table.first_chunk::<LEN>()?;
        if !idx::eq(&bytes[..4], &shape) || !idx::eq(&bytes[4..4 + extension.len()], extension) {
            return None;
        }
        Some(Self(bytes))
    }

    fn header(&self) -> &'a [u8] {
        &self.0[..HEADER]
    }

    fn rows(&self) -> impl Iterator<Item = &'a [u8]> {
        self.0[HEADER..]
            .as_chunks::<STRIDE>()
            .0
            .iter()
            .map(|row| row.as_slice())
    }

    fn active(&self) -> impl Iterator<Item = &'a [u8]> {
        self.rows().filter(|row| row[0] != 0)
    }

    fn row(&self, index: usize) -> &'a [u8] {
        let offset = HEADER + index * STRIDE;
        &self.0[offset..offset + STRIDE]
    }
}

/// The five GV100 v0x10 clock tables referenced by BIT 'C' v2.
pub struct ClkTables<'a> {
    domains: DomainTable<'a>,
    progs: ProgTable<'a>,
    naflls: NafllTable<'a>,
    adcs: AdcTable<'a>,
    controllers: ControllerTable<'a>,
}

impl<'a> ClkTables<'a> {
    /// `bit` is the BIT directory offset. Table pointers above the legacy
    /// image length (`base`) are adjusted by `expansion`.
    pub fn parse(rom: &'a [u8], bit: u32, base: u32, expansion: u32) -> Option<Self> {
        let token = rom_bit::find_bit_token(rom, bit, BitTokenId::Clock).ok()??;
        if token.data_version != 2 {
            return None;
        }
        let pointers = rom_bit::bit_token_data(rom, &token, BitTokenId::Clock).ok()?;
        let table = |slot| {
            let pointer = get::u32(pointers, slot)?;
            if pointer == 0 {
                return None;
            }
            let offset = pmu_rom_offset(rom.len(), pointer, base, expansion)?;
            rom.get(offset..)
        };
        let tables = Self {
            domains: DomainTable::parse(table(0x08)?, [0x10, 7, 9, DOMAIN_COUNT], &[])?,
            progs: ProgTable::parse(
                table(0x0c)?,
                [0x10, 8, PROG_BASE_BYTES as u8, PROG_COUNT],
                &[PROG_SLAVE_BYTES as u8, PROG_SLAVE_COUNT as u8, 2, 1],
            )?,
            naflls: NafllTable::parse(table(0x10)?, [0x10, 6, 15, 10], &[])?,
            adcs: AdcTable::parse(table(0x14)?, [0x10, 9, 3, 9], &[])?,
            controllers: ControllerTable::parse(table(0x18)?, [0x10, 7, 42, 10], &[])?,
        };
        tables.validate()?;
        Some(tables)
    }

    fn validate(&self) -> Option<()> {
        for domain in self.domains.rows() {
            match domain[0] {
                0 => continue,
                1 | 2 if domain[1] <= domain[2] && domain[2] < PROG_COUNT => {}
                _ => return None,
            }
            if domain[0] == 2
                && (domain[3] >= DOMAIN_COUNT || self.domains.row(domain[3] as usize)[0] != 1)
            {
                return None;
            }
        }
        if self
            .progs
            .rows()
            .any(|row| row[0] & 0xf > 2 || prog_source(row) > 2)
        {
            return None;
        }
        let mut programs = 0u32;
        let mut points = 0;
        for (domain, program, row) in self.vf_programs() {
            let bit = 1 << program;
            let count = vf_points_for(row);
            if row[0] & 0xf == 2
                || programs & bit != 0
                || (count == GPC_VF_POINTS) != (domain == 0 && points == 0)
                || idx::u16(row, 1) == 0
            {
                return None;
            }
            programs |= bit;
            points += count;
        }
        if points != VF_COUNT
            || self.naflls.active().count() != NAFLL_COUNT
            || self.controllers.active().count() != NAFLL_COUNT
        {
            return None;
        }
        let mut adc_ids = 0u16;
        for row in self.adcs.active() {
            let id = row[2];
            if row[0] != 2 || !matches!(id, 0 | 3..=8) || (adc_ids & (1 << id)) != 0 {
                return None;
            }
            adc_ids |= 1 << id;
        }
        if adc_ids.count_ones() as usize != ADC_COUNT {
            return None;
        }
        for (nafll, fc) in self.naflls.active().zip(self.controllers.active()) {
            if nafll[0] != 1
                || nafll[1] >= DOMAIN_COUNT
                || nafll[2] >= 32
                || usize::from(nafll[5]) >= ADC_COUNT
                || fc[0] != 1
                || fc[1] >= DOMAIN_COUNT
            {
                return None;
            }
        }
        Some(())
    }

    /// ADC IDs in the order expected by `encode_set` for CLK_ADC.
    pub fn adc_ids(&self) -> impl Iterator<Item = u8> + '_ {
        self.adcs.active().map(|row| row[2])
    }

    /// Encodes one SET window into the start of `out`. Bytes beyond the
    /// window are untouched. CLK_ADC requires seven (offset, gain) pairs in
    /// the order returned by `adc_ids`. Missing or out-of-range calibration
    /// and short buffers are rejected before changing the output.
    pub fn encode_set(
        &self,
        group: ClkGroup,
        out: &mut [u8],
        adc_calibration: Option<&[(i8, i8); ADC_COUNT]>,
    ) -> Option<()> {
        let calibration = if group == ClkGroup::Adc {
            let pairs = adc_calibration?;
            if pairs
                .iter()
                .any(|&(offset, gain)| !(-64..=63).contains(&offset) || !(-16..=15).contains(&gain))
            {
                return None;
            }
            Some(pairs)
        } else {
            None
        };
        let out = out.get_mut(..group.set_window().len)?;
        idx::zero(out);
        match group {
            ClkGroup::Domain => self.encode_domains(out),
            ClkGroup::Prog => self.encode_progs(out),
            ClkGroup::Adc => self.encode_adcs(out, calibration?),
            ClkGroup::Nafll => self.encode_naflls(out),
            ClkGroup::VfPoint => self.encode_vf_points(out),
            ClkGroup::FreqController => self.encode_controllers(out),
        }
        Some(())
    }

    fn vf_programs(&self) -> impl Iterator<Item = (usize, usize, &'a [u8])> + '_ {
        self.domains
            .rows()
            .enumerate()
            .filter(|(_, row)| row[0] == 1)
            .flat_map(move |(domain, row)| {
                (usize::from(row[1])..=usize::from(row[2]))
                    .map(move |program| (domain, program, self.progs.row(program)))
            })
    }

    fn encode_domains(&self, out: &mut [u8]) {
        let mut prog_mask = 0;
        let mut slave_masks = [0u32; DOMAIN_COUNT as usize];
        for (i, row) in self.domains.rows().enumerate() {
            if row[0] != 0 {
                prog_mask |= 1 << i;
            }
            if row[0] == 2 {
                slave_masks[row[3] as usize] |= 1 << i;
            }
        }
        write_clk_header(out, ClkGroup::Domain, 1, 0xff, DOMAIN_COUNT);
        idx::put_u32(out, 0x0c, prog_mask);
        idx::put_u16(out, 0x14, idx::u16(self.domains.header(), 5));
        idx::put_u16(out, 0x1a, 0xffff);
        out[0x1c] = 0x31;
        out[0x1f] = 1;
        out[0x20] = 1;
        out[0x24] = 1;
        idx::copy(
            &mut out[0x50..0x60],
            &[
                0, 2, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
            ],
        );
        for (i, row) in self.domains.rows().enumerate() {
            let entry = clk_entry(out, DOMAIN_SET, i);
            let (which, api, nafll) = DOMAIN_META[i];
            entry[0] = [3, 5, 6][row[0] as usize];
            idx::put_u32(entry, 4, u32::from(which));
            idx::put_u32(entry, 8, api);
            if row[0] == 0 {
                entry[0x0c] = u8::from(i == 9);
                idx::put_u16(entry, 0x14, idx::u16(row, 3));
                continue;
            }
            entry[0x0c] = u8::from(nafll);
            entry[0x0d] = if nafll {
                1
            } else if i == 2 {
                0
            } else {
                2
            };
            entry[0x18] = 1;
            idx::copy(&mut entry[0x1c..0x1e], &row[1..3]);
            entry[0x54] = row[7] & 0xf;
            entry[0x55] = if nafll { row[7] >> 4 } else { 0xff };
            if row[0] == 1 {
                idx::put_u32(entry, 0x5c, slave_masks[i]);
            } else {
                entry[0x59] = row[3];
            }
        }
    }

    fn encode_progs(&self, out: &mut [u8]) {
        write_clk_header(out, ClkGroup::Prog, 2, 0xff, PROG_COUNT);
        out[0x28] = PROG_SLAVE_COUNT as u8;
        out[0x29] = 1;
        for (i, row) in self.progs.rows().enumerate() {
            let entry = clk_entry(out, PROG_SET, i);
            let kind = row[0] & 0xf;
            let source = prog_source(row);
            entry[0] = [3, 4, 1][kind as usize];
            entry[6] = source;
            idx::put_u16(entry, 8, idx::u16(row, 1));
            if source == 0 {
                entry[0x0a] = row[3];
            }
            if kind == 2 {
                continue;
            }
            entry[0x0d] = row[0] >> 7;
            entry[0x0e] = row[PROG_VF_OFFSET];
            idx::put_u32(entry, 0x10, u32::MAX);
            for (slave, bios) in row[PROG_BASE_BYTES..PROG_VF_OFFSET]
                .as_chunks::<PROG_SLAVE_BYTES>()
                .0
                .iter()
                .enumerate()
            {
                if kind == 0 {
                    let offset = 0x5d + slave * 2;
                    idx::copy(&mut entry[offset..offset + 2], &bios[..2]);
                } else {
                    let offset = 0x5e + slave * 4;
                    entry[offset] = bios[0];
                    idx::put_u16(entry, offset + 2, idx::u16(bios, 1) & 0x3fff);
                }
            }
            // The initial zero-fill covers Falcon-unread alignment pads.
        }
        let mut first = 0;
        for (_, program, row) in self.vf_programs() {
            let entry = clk_entry(out, PROG_SET, program);
            let end = first + vf_points_for(row);
            idx::put_u16(entry, 0x10, first as u16);
            idx::put_u16(entry, 0x12, (end - 1) as u16);
            first = end;
        }
    }

    fn encode_adcs(&self, out: &mut [u8], calibration: &[(i8, i8); ADC_COUNT]) {
        let mut shared = [0u32; ADC_COUNT];
        for row in self.naflls.active() {
            shared[row[5] as usize] |= 1 << row[2];
        }
        let mask = write_clk_header(out, ClkGroup::Adc, 1, 3, ADC_COUNT as u8);
        out[0x0c] = 1;
        idx::put_u32(out, 0x10, mask);
        for (i, row) in self.adcs.active().enumerate() {
            let entry = clk_entry(out, ADC_SET, i);
            let (offset, gain) = calibration[i];
            entry[0] = row[0];
            entry[4] = row[2];
            entry[7] = 1;
            idx::put_u32(entry, 8, shared[i]);
            entry[0x15] = 1;
            entry[0x18] = offset as u8;
            entry[0x19] = gain as u8;
            entry[0x1c] = 0xff;
        }
    }

    fn encode_naflls(&self, out: &mut [u8]) {
        let mut gpc_mask = 0;
        for (i, row) in self.naflls.active().enumerate() {
            if row[1] == 0 {
                gpc_mask |= 1 << i;
            }
        }
        let mask = write_clk_header(out, ClkGroup::Nafll, 1, 1, NAFLL_COUNT as u8);
        let non_gpc = mask ^ gpc_mask;
        idx::put_u32(out, 0x0c, non_gpc | 1);
        idx::put_u32(out, 0x10, LUT_STEP_UV);
        idx::put_u32(out, 0x14, LUT_MIN_UV);
        out[0x18] = GPC_VF_POINTS as u8;
        idx::put_u32(out, 0x1c, mask);
        idx::put_u32(out, 0x20, non_gpc);
        for (i, row) in self.naflls.active().enumerate() {
            let entry = clk_entry(out, NAFLL_SET, i);
            entry[0] = row[0];
            entry[4] = row[2];
            entry[5] = row[7] & 0x1f;
            idx::copy(&mut entry[6..8], &row[5..7]);
            idx::put_u16(entry, 0x0a, idx::u16(row, 11));
            idx::put_u16(entry, 0x0c, 1);
            idx::put_u32(entry, 0x10, DOMAIN_META[row[1] as usize].1);
            idx::put_u16(entry, 0x16, u16::from(row[3] >> 2));
            entry[0x1c] = 1;
            idx::put_u16(entry, 0x1e, idx::u16(row, 13));
            idx::put_u16(entry, 0x20, u16::from(row[9]));
            entry[0x22] = row[10];
            entry[0x23] = (row[7] >> 5) & 1;
            entry[0x24] = 1;
            let broadcast = if i == 0 { gpc_mask } else { non_gpc & (1 << i) };
            idx::put_u32(entry, 0x28, broadcast);
        }
    }

    fn encode_vf_points(&self, out: &mut [u8]) {
        write_clk_header(out, ClkGroup::VfPoint, 5, 0xff, VF_COUNT as u8);
        let mut point = 0;
        for (_, _, row) in self.vf_programs() {
            if vf_points_for(row) == GPC_VF_POINTS {
                for i in 0..GPC_VF_POINTS {
                    let entry = clk_entry(out, VF_SET, point);
                    entry[0] = 3;
                    idx::put_u32(entry, 8, LUT_MIN_UV + (i as u32) * LUT_STEP_UV);
                    point += 1;
                }
            } else {
                let entry = clk_entry(out, VF_SET, point);
                entry[0] = 2;
                idx::put_u16(entry, 6, idx::u16(row, 1));
                point += 1;
            }
        }
    }

    fn encode_controllers(&self, out: &mut [u8]) {
        write_clk_header(out, ClkGroup::FreqController, 1, 0xff, NAFLL_COUNT as u8);
        idx::put_u32(out, 0x0c, u32::from(idx::u16(self.controllers.header(), 4)));
        out[0x11] = self.controllers.header()[6] & 1;
        for (i, row) in self.controllers.active().enumerate() {
            let entry = clk_entry(out, FC_SET, i);
            entry[0] = row[0];
            idx::copy(&mut entry[5..8], &row[2..5]);
            idx::put_u32(entry, 8, DOMAIN_META[row[1] as usize].1);
            idx::copy(&mut entry[0x0c..0x14], &row[26..34]);
            idx::copy(&mut entry[0x24..0x38], &row[6..26]);
            entry[0x39] = row[5];
            entry[0x3a] = row[38];
        }
    }
}

fn prog_source(row: &[u8]) -> u8 {
    (row[0] >> 4) & 7
}

fn vf_points_for(row: &[u8]) -> usize {
    if prog_source(row) == 2 {
        GPC_VF_POINTS
    } else {
        1
    }
}

fn write_clk_header(out: &mut [u8], group: ClkGroup, kind: u8, tag: u8, count: u8) -> u32 {
    let mask = u32::MAX >> (32 - count.min(32));
    write_boardobjgrp_e32_header(out, group as u8, count, mask);
    // E255 and E512 share the prefix and extend the E32 object mask.
    out[0] = kind;
    out[1] = tag;
    for offset in (32..usize::from(count)).step_by(8) {
        out[8 + offset / 8] = u8::MAX >> (8 - (usize::from(count) - offset).min(8));
    }
    mask
}

fn clk_entry(out: &mut [u8], window: ClkWindow, index: usize) -> &mut [u8] {
    let offset = window.header + index * window.entry;
    &mut out[offset..offset + window.entry]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClkVfPoint {
    pub freq_mhz: u32,
    pub volt_uv: u32,
}

/// Borrowed view of the 128 evaluated GPC voltage points.
pub struct ClkVfCurve<'a> {
    entries: &'a [[u8; VF_STATUS.entry]],
}

impl<'a> ClkVfCurve<'a> {
    /// `status` starts at the GET_STATUS window (0x0b8c50 in the super-surface).
    /// The header and all GPC rows must be present. Frequencies can plateau
    /// while voltages increase strictly.
    pub fn parse(status: &'a [u8]) -> Option<Self> {
        let header = status.get(..VF_STATUS.header)?;
        if header[0] != 5
            || header[2] != ClkGroup::VfPoint as u8
            || !(GPC_VF_POINTS..=512).contains(&usize::from(idx::u16(header, 4)))
        {
            return None;
        }
        let entries =
            rom_bit::table_slice(status, VF_STATUS.header, 0, VF_STATUS.entry, GPC_VF_POINTS)?
                .as_chunks::<{ VF_STATUS.entry }>()
                .0;
        let curve = Self { entries };
        let mut last_freq = 0;
        let mut last_volt = 0;
        for (i, entry) in entries.iter().enumerate() {
            if header[8 + i / 8] & (1 << (i % 8)) == 0 || entry[0] != 3 {
                return None;
            }
            let point = decode_vf_status(entry);
            if point.freq_mhz == 0 || point.freq_mhz < last_freq || point.volt_uv <= last_volt {
                return None;
            }
            last_freq = point.freq_mhz;
            last_volt = point.volt_uv;
        }
        Some(curve)
    }

    pub fn points(&self) -> impl DoubleEndedIterator<Item = ClkVfPoint> + '_ {
        self.entries.iter().map(decode_vf_status)
    }

    /// Minimum recorded voltage providing at least `target_mhz`.
    pub fn min_voltage_for_freq(&self, target_mhz: u32) -> Option<u32> {
        self.points()
            .find(|point| point.freq_mhz >= target_mhz)
            .map(|point| point.volt_uv)
    }

    /// Highest recorded frequency at or below `voltage_uv`.
    pub fn freq_at_voltage(&self, voltage_uv: u32) -> Option<u32> {
        self.points()
            .rfind(|point| point.volt_uv <= voltage_uv)
            .map(|point| point.freq_mhz)
    }
}

fn decode_vf_status(entry: &[u8; VF_STATUS.entry]) -> ClkVfPoint {
    // Stock captures contain the evaluated u32 pair at +0x0c and +0x10.
    ClkVfPoint {
        freq_mhz: idx::u32(entry, 0x0c),
        volt_uv: idx::u32(entry, 0x10),
    }
}

#[cfg(test)]
#[path = "pmu_clk_groups_tests.rs"]
mod tests;
