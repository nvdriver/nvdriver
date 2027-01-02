//! The setting of the GPC PLL (`0x137000`) of a Maxwell board for a core clock and a rail voltage, as
//! 580.178.04 computes it. All clocks here are 2x clocks (GPC2CLK), as in the VBIOS. No register is read or
//! written, and nothing is said about the order of the writes, except whether N can slide.
//!
//! In its noise-aware mode the PLL follows the rail. Its output is
//! `reference * (N * 8192 + 4096 + SDM + scale * steps * 128) / (M * 8192) / P`, where `steps` is the voltage in
//! steps of the detector ([`Detector`]) and `scale` falls with the voltage. So a setting is right only for the
//! voltage that it was computed for.
//!
//! The limits are entry 8 of the PLL Info Table. It has two records: one for high clocks, one for low clocks.
//! GM107 and GM108 search all pairs of P and M (`_nv019860rm`), GM200, GM204 and GM206 take the lowest P
//! (`_nv020107rm`). The tests compare both with stock's own code, run offline.
use super::chip_arch::BootId;
use super::rom_bit::BitTokenId;
use super::vbios_image::{Shape, VbiosError, VbiosImage};
use super::vbios_memclk::{self, pll_record, pll_row, pll_table, Limits, PLL_RECORD_BYTES};
use crate::le::idx::u32 as le32;

/// The GPC PLL in the PLL Info Table and in the noise-aware PLL table.
const GPC_PLL: u8 = 8;
/// The scale without a table entry, as `(slope, offset)`: `(offset + slope * mV) / 10000`.
const DEFAULT_SCALE: (i64, i64) = (-946, 1_250_000);
/// The unit of SDM is 1/8192 of N, and the register has only the upper bits.
const ONE: i64 = 8192;
const SDM_STEP: i64 = 256;
const SDM_MAX: i64 = ONE / 2;
/// The scale has seven bits in `0x137010`.
const SCALE_MAX: i64 = 0x7f;
/// P has six bits in `0x137004`.
const P_MAX: i64 = 0x3f;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not a chip that the rules were read for.
    Chip,
    Limits(vbios_memclk::Refusal),
    /// The entry has not two whole records, or the switch clocks or the reference clocks are of no use.
    Entry,
    NoiseTable(VbiosError),
    /// The VBIOS turns the noise-aware mode off. Stock's setting for that is not known.
    NoiseAwareOff,
}

impl From<VbiosError> for Refusal {
    fn from(error: VbiosError) -> Self {
        Self::Limits(error.into())
    }
}

/// What the voltage detector of the PLL counts: steps of `step_uv` above `zero_uv`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detector {
    zero_uv: i64,
    /// Above 0.
    step_uv: i64,
}

/// More than the calibration fuse of a GM107 can give.
const ZERO_MAX_UV: u32 = 10_000_000;
/// No rail of a GPU gets near this.
const RAIL_MAX_UV: u32 = 2_000_000;

impl Detector {
    /// `None` for values that no calibration gives.
    pub fn new(zero_uv: u32, step_uv: u32) -> Option<Self> {
        (step_uv != 0 && zero_uv <= ZERO_MAX_UV).then_some(Self {
            zero_uv: zero_uv.into(),
            step_uv: step_uv.into(),
        })
    }

    /// The detector of a GM107 or GM108 (`_nv019849rm`), from its calibration fuse `0x212ac` and `0x137014`. `None`
    /// for a chip without a calibration. A GM20x has other fuses, which are not read here.
    pub fn gm107(fuse: u32, dvfs1: u32) -> Option<Self> {
        let step_uv = ((fuse >> 14) & 0x3ff) + ((fuse >> 24) & 0x3f) * 1000;
        let mut zero_uv =
            ((fuse >> 4) & 0x3ff) * 1000 + (fuse & 0xf) * 100 + step_uv * ((dvfs1 >> 8) & 0x7f);
        if fuse >> 30 == 1 {
            zero_uv += 11_000; // the default of the registry value `RmNapllCalVoltOffset`
        }
        Self::new(zero_uv, step_uv)
    }

    /// The nearest step, away from zero at a half (`_nv020518rm`).
    pub fn steps(&self, uv: u32) -> i64 {
        let above = i64::from(uv) - self.zero_uv;
        let half = self.step_uv / 2;
        (above + if above < 0 { -half } else { half }) / self.step_uv
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Search {
    Gm107,
    Gm20x,
}

/// Which limits a setting is from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Range {
    #[default]
    High = 0,
    Low = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    pub range: Range,
    pub m: u8,
    pub n: u8,
    pub p: u8,
    /// -4096 to 4096 in steps of 256. The register has `sdm / 256`.
    pub sdm: i16,
    /// The DFS coefficient in `0x137010`.
    pub scale: u8,
    /// The clock that the setting gives at its voltage.
    pub khz: u32,
}

impl Setting {
    /// Whether the PLL can go from `self` to `next` while it runs. With another M or P, stock takes the clock from
    /// the bypass, sets the PLL and goes back.
    pub fn slides_to(&self, next: &Self) -> bool {
        (self.m, self.p) == (next.m, next.p)
    }
}

/// What the VBIOS says about the GPC PLL.
#[derive(Clone, Debug)]
pub struct GpcPll {
    search: Search,
    /// By [`Range`].
    limits: [Limits; 2],
    /// Below the first clock [`Range::Low`] counts, above the second one [`Range::High`].
    switch_khz: [u64; 2],
    scale: (i64, i64),
}

impl GpcPll {
    pub fn from_image<R: FnMut(u32) -> Option<u32>>(
        image: &mut VbiosImage<R>,
        chip: BootId,
    ) -> Result<Self, Refusal> {
        let search = match chip.chip_id {
            0x117 | 0x118 => Search::Gm107,
            0x120 | 0x124 | 0x126 => Search::Gm20x,
            _ => return Err(Refusal::Chip),
        };
        let table = pll_table(image).map_err(Refusal::Limits)?;
        let row = pll_row(image, table, GPC_PLL).map_err(Refusal::Limits)?;
        if table.entry_size < 16 || image.u8(row + 11)? != 2 {
            return Err(Refusal::Entry);
        }
        let record_size = image.u8(table.at + 4)?;
        if record_size < PLL_RECORD_BYTES {
            return Err(Refusal::Entry);
        }
        let mut record = |at| pll_record(image, row, GPC_PLL, at).map_err(Refusal::Limits);
        let limits = [record(0)?, record(record_size.into())?];
        let mhz = |at| image.u16(at).map(|mhz| u64::from(mhz) * 1000);
        let [highest, lower, upper] = [row + 7, row + 12, row + 14].map(mhz);
        let switch_khz = [lower?, upper?];
        if highest? != limits[0].reference
            || switch_khz[0] > switch_khz[1]
            || limits.iter().any(|limits| {
                *limits.vco.start() == 0
                    || *limits.p.end() == 0
                    || [&limits.vco, &limits.input, &limits.m, &limits.n, &limits.p]
                        .into_iter()
                        .any(|range| range.is_empty())
            })
        {
            return Err(Refusal::Entry);
        }
        Ok(Self {
            search,
            limits,
            switch_khz,
            scale: scale_rule(image)?,
        })
    }

    /// The setting for `khz` at `uv` on the rail. Between the two switch clocks, the range in use stays: `in_use` is
    /// that of the setting before, [`Range::High`] when there is none. `None` if the search finds none or if a value
    /// does not fit its register.
    ///
    /// A setting can be above the highest VCO clock of the VBIOS: on GM107 stock raises that limit to 2 % above
    /// `khz`. So the caller has to keep `khz` within what the board allows.
    pub fn setting(
        &self,
        khz: u32,
        uv: u32,
        detector: &Detector,
        in_use: Range,
    ) -> Option<Setting> {
        if uv > RAIL_MAX_UV {
            return None;
        }
        let khz = i64::from(khz);
        let range = match self.switch_khz {
            [_, upper] if khz > upper as i64 => Range::High,
            [lower, _] if khz < lower as i64 => Range::Low,
            _ => in_use,
        };
        let (slope, offset) = self.scale;
        let scale = ((slope * i64::from(uv / 1000) + offset) / 10_000).max(0);
        if scale > SCALE_MAX {
            return None;
        }
        let limits = &self.limits[range as usize];
        let part = scale * detector.steps(uv) * 128;
        let (m, n, p, sdm) = match self.search {
            Search::Gm107 => gm107_search(khz, part, limits),
            Search::Gm20x => gm20x_search(khz, part, limits),
        }?;
        let vco = vco_khz(limits, m, n, sdm + part);
        // Stock divergence SD-5686: stock's search gives a value also if its register field is too small for it.
        Some(Setting {
            range,
            m: u8::try_from(m).ok()?,
            n: u8::try_from(n).ok().filter(|&n| n != 0)?,
            p: u8::try_from(p).ok().filter(|_| p <= P_MAX)?,
            sdm: i16::try_from(sdm).ok()?,
            scale: scale as u8,
            khz: u32::try_from(vco / p).ok()?,
        })
    }
}

/// The noise-aware PLL table of BIT 'C' version 1. Version 0x10 (GM107, GM108) has no scale for the PLL.
fn scale_rule<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
) -> Result<(i64, i64), Refusal> {
    let mut read = || {
        let token = image.token(BitTokenId::Clock, 1..=1, 16)?;
        let at = image.u16(token.at + 14)?;
        let at = image.relocate(at.into())?;
        let sizes = |version| match version {
            0x10 => Some((11, 7)),
            0x20 => Some((11, 9)),
            _ => None,
        };
        let table = image.header(at, Shape::Plain, sizes)?.whole()?;
        if image.u8(at + 4)? == 0 {
            return Ok(None);
        }
        if table.version == 0x10 {
            return Ok(Some(DEFAULT_SCALE));
        }
        let row = image.find(table, GPC_PLL)?;
        let row: [u8; 9] = image.bytes(row)?;
        let signed = |at| i64::from(le32(&row, at) as i32);
        Ok(Some((signed(1), signed(5))))
    };
    match read() {
        Ok(Some(rule)) => Ok(rule),
        Ok(None) => Err(Refusal::NoiseAwareOff),
        Err(error) => Err(Refusal::NoiseTable(error)),
    }
}

/// The VCO clock. `fraction` is SDM and the part of the voltage.
fn vco_khz(limits: &Limits, m: i64, n: i64, fraction: i64) -> i64 {
    ((n * ONE + ONE / 2 + fraction) * limits.reference as i64).div_euclid(m * ONE)
}

/// `ONE * vco / (reference / m)`, to the nearest.
fn multiplier(limits: &Limits, m: i64, vco: i64) -> i64 {
    let reference = limits.reference as i64;
    (vco * m * ONE + reference / 2) / reference
}

fn bounds(range: &core::ops::RangeInclusive<u64>) -> (i64, i64) {
    (*range.start() as i64, *range.end() as i64)
}

/// `_nv019860rm`: each P from high to low and each M, with the N next to the target. The last of the smallest
/// errors wins.
fn gm107_search(khz: i64, part: i64, limits: &Limits) -> Option<(i64, i64, i64, i64)> {
    let reference = limits.reference as i64;
    let (low, high) = bounds(&limits.vco);
    let (n_low, n_high) = bounds(&limits.n);
    let (p_low, p_high) = bounds(&limits.p);
    let above = khz + khz / 50;
    if above == 0 {
        return None;
    }
    let top = high.max(above).max(2 * low);
    let clamp = |p: i64| p.min(p_high).max(p_low).max(1);
    let mut best: Option<(i64, _)> = None;
    for p in (clamp(low / above)..=clamp((top + above - 1) / above)).rev() {
        for m in limits.dividers(limits.reference) {
            let m = m as i64;
            let near = ((khz * p * m - reference / 2) * 64 - part / 128 * reference)
                .div_euclid(reference * 64);
            let from = near - i64::from(near > n_low);
            let to = near + i64::from(near < n_high);
            for n in from.max(n_low)..=to.min(n_high) {
                let exact = multiplier(limits, m, khz * p) - n * ONE - ONE / 2 - part;
                let sdm = round_sdm(exact);
                let vco = vco_khz(limits, m, n, sdm + part);
                if !(low..=top).contains(&vco) {
                    continue;
                }
                let error = ((vco + p / 2) / p - khz).abs();
                if best.is_none_or(|(least, _)| error <= least) {
                    best = Some((error, (m, n, p, sdm)));
                }
            }
        }
    }
    best.map(|(_, found)| found)
}

/// Up from 0xb1 of a step, else down.
fn round_sdm(exact: i64) -> i64 {
    let down = exact & !(SDM_STEP - 1);
    let up = if exact - down >= 0xb1 { SDM_STEP } else { 0 };
    (down + up).clamp(-SDM_MAX, SDM_MAX)
}

/// `_nv020107rm` and `_nv020109rm`: the lowest P that the VCO allows, the lowest M, and the nearest N. SDM goes
/// down to a step. A clock outside the limits gives the nearest one inside.
fn gm20x_search(khz: i64, part: i64, limits: &Limits) -> Option<(i64, i64, i64, i64)> {
    let reference = limits.reference as i64;
    let (low, high) = bounds(&limits.vco);
    let (n_low, n_high) = bounds(&limits.n);
    let (p_low, p_high) = bounds(&limits.p);
    let m = *limits.m.start() as i64;
    if khz == 0 || m == 0 {
        return None;
    }
    let p = ((low + khz - 1) / khz).min(p_high).max(p_low).max(1);
    let vco = (khz * p).min(high).max(low);
    let input = (reference + m / 2) / m;
    if input == 0 {
        return None;
    }
    let mut n = ((vco + input / 2) / input).min(n_high).max(n_low);
    n += i64::from(n * input < low) - i64::from(n * input > high);
    n = (n * ONE - part).div_euclid(ONE);
    let mut sdm = multiplier(limits, m, vco) - part - ONE / 2 - n * ONE;
    if sdm > SDM_MAX {
        let more = (sdm - SDM_MAX - 1) / ONE + 1;
        (sdm, n) = (sdm - more * ONE, n + more);
    } else if sdm < -SDM_MAX {
        let less = (-sdm - SDM_MAX - 1) / ONE + 1;
        (sdm, n) = (sdm + less * ONE, n - less);
    }
    Some((m, n, p, sdm & !(SDM_STEP - 1)))
}

#[cfg(test)]
#[path = "maxwell_gpc_pll_tests.rs"]
mod tests;
